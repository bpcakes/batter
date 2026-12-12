//! Startup refuses a schema that cannot give each claim its own generation.

use runledger_postgres::jobs::{claim_prestart_jobs, reap_expired_leases_with_diagnostics};
use runledger_postgres::{DbPool, JobStatusTriggerProblem, SchemaCompatibilityError};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};

mod support;

const DROP: &str = "DROP TRIGGER trg_job_queue_status_transition ON job_queue";
// Recover only the object DDL from the installed migrations, as documented on
// JobStatusTriggerInvalid. Replaying a migration would repeat its table changes.
fn trigger_wiring() -> &'static str {
    let migration = include_str!("../migrations/202611300001_job_claim_generation.up.sql");
    &migration[migration.find("CREATE TRIGGER").expect("trigger DDL")..]
}

async fn execute(pool: &DbPool, statement: &'static str) {
    sqlx::raw_sql(statement)
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
}

fn problems(error: SchemaCompatibilityError) -> Vec<JobStatusTriggerProblem> {
    match error {
        SchemaCompatibilityError::JobStatusTriggerInvalid { problems } => problems,
        other => panic!("expected an invalid status trigger, got {other:?}"),
    }
}

#[tokio::test]
async fn startup_rejects_a_missing_disabled_or_miswired_claim_generation_trigger() {
    let (pool, database) = setup_ephemeral_pool("status_trigger_startup", 4).await;
    support::migrate_profiled(&pool)
        .await
        .expect("the migrated schema is accepted");
    support::verify_profiled(&pool)
        .await
        .expect("the migrated schema verifies");

    for (break_trigger, expected) in [
        (
            "ALTER TABLE job_queue DISABLE TRIGGER trg_job_queue_status_transition",
            JobStatusTriggerProblem::NotEnabledForOriginWrites,
        ),
        (DROP, JobStatusTriggerProblem::Missing),
        (
            "DROP TRIGGER trg_job_queue_status_transition ON job_queue;
             CREATE TRIGGER trg_job_queue_status_transition
             BEFORE UPDATE OF status ON job_queue FOR EACH ROW
             WHEN (NEW.priority > 0)
             EXECUTE FUNCTION record_job_queue_status_transition()",
            JobStatusTriggerProblem::UnexpectedWhenCondition,
        ),
        (
            "DROP TRIGGER trg_job_queue_status_transition ON job_queue;
             CREATE TRIGGER trg_job_queue_status_transition
             AFTER UPDATE OF status ON job_queue FOR EACH ROW
             EXECUTE FUNCTION record_job_queue_status_transition()",
            JobStatusTriggerProblem::WrongFiringEvents,
        ),
        (
            "DROP TRIGGER trg_job_queue_status_transition ON job_queue;
             CREATE TRIGGER trg_job_queue_status_transition
             BEFORE UPDATE OF stage ON job_queue FOR EACH ROW
             EXECUTE FUNCTION record_job_queue_status_transition()",
            JobStatusTriggerProblem::StatusUpdateNotCovered,
        ),
    ] {
        execute(&pool, break_trigger).await;

        // Both startup paths must refuse: a process may call only one of them.
        let verified = support::verify_profiled(&pool)
            .await
            .expect_err("the read-only check must refuse this trigger");
        assert!(
            verified
                .to_string()
                .contains("trg_job_queue_status_transition"),
            "the error must name the trigger: {verified}"
        );
        assert_eq!(problems(verified), vec![expected]);
        let migrated = support::migrate_profiled(&pool)
            .await
            .expect_err("migration must refuse this trigger");
        assert_eq!(problems(migrated), vec![expected]);

        if expected != JobStatusTriggerProblem::Missing {
            execute(&pool, DROP).await;
        }
        execute(&pool, trigger_wiring()).await;
        support::verify_profiled(&pool)
            .await
            .expect("the restored trigger is accepted");
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn recovered_status_function_can_reap_a_deferred_lease_and_number_its_next_claim() {
    let (pool, database) = setup_ephemeral_pool("recover_status_function", 4).await;
    let job_type = "jobs.test.trigger_recovery";
    support::register_test_job_definition(&pool, job_type).await;
    let id = support::enqueue_test_job(&pool, job_type, None, &serde_json::json!({})).await;
    let claims = claim_prestart_jobs(&pool, "worker", 60, 1)
        .await
        .expect("claim");
    assert_eq!(claims[0].id, id);
    let generation = support::claim_generation(&pool, id).await;
    sqlx::query(
        "UPDATE job_queue SET lease_expires_at = now(), reap_deferred_until = now() WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("seed an expired, due deferral");

    let definition = || {
        sqlx::query_scalar::<_, String>(
            "SELECT pg_get_functiondef(p.oid)
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = current_schema() AND p.proname = 'record_job_queue_status_transition'
               AND p.pronargs = 0",
        )
        .fetch_one(&pool)
    };
    let installed = definition().await.expect("read migrated function");
    execute(&pool, DROP).await;
    execute(&pool, "DROP FUNCTION record_job_queue_status_transition()").await;
    let migration = include_str!("../migrations/202612010001_reaper_deferral.up.sql");
    let function_and_acl = &migration[migration
        .find("CREATE OR REPLACE FUNCTION")
        .expect("function DDL")..];
    let mut tx = pool.begin().await.expect("begin recovery");
    for sql in [function_and_acl, trigger_wiring()] {
        sqlx::raw_sql(sql)
            .execute(&mut *tx)
            .await
            .expect("restore status trigger");
    }
    tx.commit().await.expect("commit recovery");
    support::verify_profiled(&pool)
        .await
        .expect("restored wiring verifies");
    assert_eq!(
        definition().await.expect("read recovered function"),
        installed
    );
    let public_execute: bool = sqlx::query_scalar(
        "SELECT has_function_privilege('public', 'record_job_queue_status_transition()', 'EXECUTE')",
    ).fetch_one(&pool).await.expect("inspect restored function ACL");
    assert!(!public_execute);

    let reap = reap_expired_leases_with_diagnostics(&pool, 1, 1000)
        .await
        .expect("reap");
    assert_eq!(reap.deferred_row_error_count, 0);
    assert_eq!(reap.summary.processed, 1);
    let pending: bool = sqlx::query_scalar(
        "SELECT status = 'PENDING' AND reap_deferred_until IS NULL FROM job_queue WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("read released lease");
    assert!(pending);
    let next = claim_prestart_jobs(&pool, "worker", 60, 1)
        .await
        .expect("reclaim");
    assert_eq!(next[0].id, id);
    assert_eq!(support::claim_generation(&pool, id).await, generation + 1);
    teardown_ephemeral_pool(pool, database).await;
}
