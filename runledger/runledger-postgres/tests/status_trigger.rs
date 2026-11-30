//! Startup refuses a schema that cannot give each claim its own generation.

use runledger_postgres::{DbPool, JobStatusTriggerProblem, SchemaCompatibilityError};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};

mod support;

const DROP: &str = "DROP TRIGGER trg_job_queue_status_transition ON job_queue";
const RESTORE: &str = "CREATE TRIGGER trg_job_queue_status_transition
     BEFORE UPDATE OF status ON job_queue
     FOR EACH ROW EXECUTE FUNCTION record_job_queue_status_transition()";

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
        execute(&pool, RESTORE).await;
        support::verify_profiled(&pool)
            .await
            .expect("the restored trigger is accepted");
    }

    teardown_ephemeral_pool(pool, database).await;
}
