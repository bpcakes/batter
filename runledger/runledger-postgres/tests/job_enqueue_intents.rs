#[path = "support/intent_inspection.rs"]
mod intent_inspection;
mod metrics;
mod promotion;
mod retention;
mod retries;
mod timeouts;

use intent_inspection::inspect_intent;
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use runledger_core::jobs::{JobStage, JobStatus, JobType};
use runledger_postgres::jobs::{
    JobDefinitionUpdate, JobEnqueue, JobEnqueueIntent, JobEnqueueIntentDisposition,
    JobEnqueueIntentListFilter, JobEnqueueIntentMetricsFilter, JobEnqueueIntentMetricsRecord,
    JobEnqueueIntentOutcome, JobEnqueueIntentPromotionReport, JobEnqueueIntentReadMetricsFilter,
    JobEnqueueIntentRecord, JobEnqueueIntentState, JobEnqueueIntentStatus, JobReadScope,
    delete_promoted_job_enqueue_intents_before, delete_promoted_job_enqueue_intents_for_jobs_tx,
    enqueue_job, get_job_by_id, get_job_enqueue_intent_metrics,
    get_job_enqueue_intent_metrics_with_scope, list_job_enqueue_intents, list_job_events,
    promote_job_enqueue_intents_for_types, record_job_enqueue_intent, record_job_enqueue_intent_tx,
    update_job_definition,
};
use runledger_test_support::{
    EphemeralDatabase, record_postgres_server_version, setup_ephemeral_pool,
    teardown_ephemeral_pool,
};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Uuid};
use tokio::time::{sleep, timeout};

use crate::support;

use support::register_test_job_definition;

const JOB_TYPE: JobType<'static> = JobType::new("jobs.test.enqueue_intent");

async fn setup_job_pool(
    prefix: &str,
    connections: u32,
    diagnostic: &str,
) -> (PgPool, EphemeralDatabase) {
    let (pool, database) = setup_ephemeral_pool(prefix, connections).await;
    record_postgres_server_version(&pool, diagnostic).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    (pool, database)
}

async fn record_intent(pool: &PgPool, payload: &Value, key: &str) -> JobEnqueueIntentOutcome {
    record_job_enqueue_intent(pool, &JobEnqueueIntent::new(JOB_TYPE, payload, key))
        .await
        .unwrap_or_else(|error| panic!("record intent {key}: {error:?}"))
}

async fn require_intent(
    pool: &PgPool,
    organization: Option<Uuid>,
    id: Uuid,
) -> JobEnqueueIntentRecord {
    inspect_intent(pool, organization, id)
        .await
        .unwrap_or_else(|error| panic!("inspect intent {id}: {error:?}"))
        .unwrap_or_else(|| panic!("missing intent {id} for scope {organization:?}"))
}

async fn promote_intents(pool: &PgPool, limit: i64) -> JobEnqueueIntentPromotionReport {
    promote_job_enqueue_intents_for_types(pool, &[JOB_TYPE], limit)
        .await
        .expect("promote intents")
}

fn spawn_promotion(
    pool: &PgPool,
    limit: i64,
) -> tokio::task::JoinHandle<runledger_postgres::Result<JobEnqueueIntentPromotionReport>> {
    let pool = pool.clone();
    tokio::spawn(
        async move { promote_job_enqueue_intents_for_types(&pool, &[JOB_TYPE], limit).await },
    )
}

fn assert_lock_timeout(error: &runledger_postgres::Error) {
    let runledger_postgres::Error::QueryError(query_error) = error else {
        panic!("expected a lock timeout, got {error:?}");
    };
    assert_eq!(query_error.sqlstate(), Some("55P03"));
    assert!(
        query_error.source_arc().is_some(),
        "lock timeout must preserve its SQLx source"
    );
}

async fn wait_for_activity(what: &str, mut observed: impl AsyncFnMut() -> sqlx::Result<bool>) {
    timeout(Duration::from_secs(2), async {
        while !observed()
            .await
            .unwrap_or_else(|error| panic!("inspect activity for {what}: {error}"))
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(what);
}

async fn wait_for_lock(pool: &PgPool, patterns: &[&str], what: &str) {
    wait_for_activity(what, || {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM pg_stat_activity
                WHERE datname = current_database()
                  AND wait_event_type = 'Lock'
                  AND query LIKE ALL($1::text[])
             )",
        )
        .bind(patterns)
        .fetch_one(pool)
    })
    .await;
}

fn query_error_code(error: &runledger_postgres::Error) -> Option<&str> {
    match error {
        runledger_postgres::Error::QueryError(error) => Some(error.code()),
        _ => None,
    }
}

#[tokio::test]
async fn records_without_definition_and_enforces_strict_transactional_idempotency() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_record", 4).await;
    let payload = json!({"event": "analytics.capture", "value": 1});
    let intent =
        JobEnqueueIntent::new(JOB_TYPE, &payload, "analytics:1").with_stage(JobStage::Scheduled);

    let mut tx = pool.begin().await.expect("begin application transaction");
    let inserted = record_job_enqueue_intent_tx(&mut tx, &intent)
        .await
        .expect("record intent before definition");
    assert_eq!(inserted.disposition, JobEnqueueIntentDisposition::Inserted);
    assert_eq!(inserted.status(), JobEnqueueIntentStatus::Pending);
    assert_eq!(inserted.promoted_job_id(), None);
    tx.commit().await.expect("commit application transaction");

    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM job_queue")
            .fetch_one(&pool)
            .await
            .expect("count queue rows"),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM job_events")
            .fetch_one(&pool)
            .await
            .expect("count job events"),
        0
    );

    let existing = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("retry identical intent");
    assert_eq!(existing.intent_id, inserted.intent_id);
    assert_eq!(existing.disposition, JobEnqueueIntentDisposition::Existing);

    let changed_payload = json!({"event": "analytics.capture", "value": 2});
    let changed = JobEnqueueIntent::new(JOB_TYPE, &changed_payload, "analytics:1")
        .with_stage(JobStage::Scheduled);
    let error = record_job_enqueue_intent(&pool, &changed)
        .await
        .expect_err("changed retry must conflict");
    assert_eq!(
        query_error_code(&error),
        Some("job.intent_idempotency_conflict")
    );

    let rollback_payload = json!({"event": "rolled-back"});
    let rollback_intent = JobEnqueueIntent::new(JOB_TYPE, &rollback_payload, "analytics:rollback");
    let mut rollback_tx = pool.begin().await.expect("begin rollback transaction");
    let rolled_back = record_job_enqueue_intent_tx(&mut rollback_tx, &rollback_intent)
        .await
        .expect("record rolled-back intent");
    rollback_tx.rollback().await.expect("rollback intent");
    assert!(
        inspect_intent(&pool, None, rolled_back.intent_id)
            .await
            .expect("lookup rolled-back intent")
            .is_none()
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn owned_record_reports_deferred_commit_failure_as_unconfirmed() {
    const IDEMPOTENCY_KEY: &str = "deferred-commit-failure";
    const PRIVATE_FAILURE: &str = "private deferred enqueue-intent failure";

    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_commit_unconfirmed", 2).await;
    record_postgres_server_version(&pool, "enqueue-intent commit-unconfirmed regression").await;
    sqlx::raw_sql(
        "CREATE FUNCTION reject_enqueue_intent_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             RAISE EXCEPTION 'private deferred enqueue-intent failure' USING ERRCODE = '23514';
         END $$;
         CREATE CONSTRAINT TRIGGER reject_enqueue_intent_commit
         AFTER INSERT ON job_enqueue_intents
         DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION reject_enqueue_intent_commit();",
    )
    .execute(&pool)
    .await
    .expect("install deferred commit failure");

    let payload = json!({"event": "deferred-commit"});
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, IDEMPOTENCY_KEY);
    let error = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect_err("deferred constraint rejects commit");

    let runledger_postgres::Error::CommitUnconfirmed(unconfirmed) = &error else {
        panic!("shared owned-transaction helper must preserve the unknown commit outcome")
    };
    assert_eq!(
        unconfirmed.operation(),
        "commit record job enqueue intent transaction"
    );
    assert_eq!(unconfirmed.sqlstate().as_deref(), Some("23514"));
    let source = unconfirmed
        .sqlx_error()
        .as_database_error()
        .expect("database commit source");
    assert_eq!(source.message(), PRIVATE_FAILURE);
    assert!(!format!("{error:?} {error}").contains(PRIVATE_FAILURE));

    let durable_rows: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM job_enqueue_intents
         WHERE job_type = $1 AND idempotency_key = $2",
    )
    .bind(JOB_TYPE.as_str())
    .bind(IDEMPOTENCY_KEY)
    .fetch_one(&pool)
    .await
    .expect("independent durable readback");
    assert_eq!(durable_rows, 0);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn jsonb_numeric_normalization_preserves_idempotency_and_promotion() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_jsonb_numeric", 4).await;
    let exponent_payload = json!({"value": 1.7e18});
    let exponent_intent = JobEnqueueIntent::new(JOB_TYPE, &exponent_payload, "numeric-jsonb");
    let inserted = record_job_enqueue_intent(&pool, &exponent_intent)
        .await
        .expect("record exponent-form JSON number");

    let integer_payload = json!({"value": 1_700_000_000_000_000_000_u64});
    let integer_intent = JobEnqueueIntent::new(JOB_TYPE, &integer_payload, "numeric-jsonb");
    let existing = record_job_enqueue_intent(&pool, &integer_intent)
        .await
        .expect("JSONB-equivalent numeric retry");
    assert_eq!(existing.intent_id, inserted.intent_id);
    assert_eq!(existing.disposition, JobEnqueueIntentDisposition::Existing);

    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.conflicted, 0);
    assert_eq!(
        require_intent(&pool, None, inserted.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Promoted
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn validates_inputs_and_does_not_wait_on_job_definition_locks() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_validation", 4).await;
    let payload = json!({"event": "validation"});

    for (intent, expected_code) in [
        (
            JobEnqueueIntent::new(JobType::new("\t"), &payload, "invalid-job-type-tab"),
            "job.invalid_job_type",
        ),
        (
            JobEnqueueIntent::new(JobType::new("\u{a0}"), &payload, "invalid-job-type-nbsp"),
            "job.invalid_job_type",
        ),
        (
            JobEnqueueIntent::new(JOB_TYPE, &payload, "   "),
            "job.intent_invalid_idempotency_key",
        ),
        (
            JobEnqueueIntent::new(JOB_TYPE, &payload, "invalid-attempts").with_max_attempts(0),
            "job.intent_invalid_max_attempts",
        ),
        (
            JobEnqueueIntent::new(JOB_TYPE, &payload, "invalid-timeout").with_timeout_seconds(0),
            "job.intent_invalid_timeout",
        ),
        (
            JobEnqueueIntent::new(JOB_TYPE, &payload, "invalid-resource")
                .with_execution_resource("   "),
            "job.invalid_execution_resource_key",
        ),
    ] {
        let error = record_job_enqueue_intent(&pool, &intent)
            .await
            .expect_err("invalid intent must be rejected");
        assert_eq!(query_error_code(&error), Some(expected_code));
    }

    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM job_enqueue_intents")
            .fetch_one(&pool)
            .await
            .expect("count intents after input validation"),
        0
    );

    for invalid_job_type in ["\t", "\u{a0}"] {
        let error = sqlx::query(
            "INSERT INTO job_enqueue_intents (
                job_type, payload, idempotency_key, enqueue_request
             )
             VALUES ($1, '{}'::jsonb, 'direct-invalid-job-type', '{}'::jsonb)",
        )
        .bind(invalid_job_type)
        .execute(&pool)
        .await
        .expect_err("database constraint must reject Unicode-blank job types");
        let database_error = error
            .as_database_error()
            .expect("constraint failure must be a database error");
        assert_eq!(
            database_error.constraint(),
            Some("chk_job_enqueue_intents_job_type_not_blank")
        );
    }

    let mut isolation_tx = pool.begin().await.expect("begin isolation transaction");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *isolation_tx)
        .await
        .expect("set repeatable read");
    let isolation_intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "repeatable-read");
    let error = record_job_enqueue_intent_tx(&mut isolation_tx, &isolation_intent)
        .await
        .expect_err("repeatable read must be rejected");
    assert_eq!(
        query_error_code(&error),
        Some("job.intent_idempotency_unsupported_isolation")
    );
    isolation_tx
        .rollback()
        .await
        .expect("rollback isolation test");

    let mut lock_tx = pool.begin().await.expect("begin definition lock");
    sqlx::query("LOCK TABLE job_definitions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock_tx)
        .await
        .expect("lock definitions");
    let pool_clone = pool.clone();
    let record_task = tokio::spawn(async move {
        let payload = json!({"event": "not-blocked"});
        let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "definition-lock-free");
        record_job_enqueue_intent(&pool_clone, &intent).await
    });
    let outcome = timeout(Duration::from_secs(1), record_task)
        .await
        .expect("intent recording must not wait on job_definitions")
        .expect("record task must not panic")
        .expect("record intent while definitions are locked");
    assert_eq!(outcome.status(), JobEnqueueIntentStatus::Pending);
    lock_tx.rollback().await.expect("release definition lock");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn database_rejects_unicode_blank_intent_keys_and_stages() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_blank_constraints", 2).await;

    for (idempotency_key, stage, expected_constraint) in [
        (
            "\t",
            "queued",
            "chk_job_enqueue_intents_idempotency_key_not_blank",
        ),
        (
            "\u{a0}",
            "queued",
            "chk_job_enqueue_intents_idempotency_key_not_blank",
        ),
        (
            "valid-key-tab-stage",
            "\t",
            "chk_job_enqueue_intents_stage_not_blank",
        ),
        (
            "valid-key-nbsp-stage",
            "\u{a0}",
            "chk_job_enqueue_intents_stage_not_blank",
        ),
    ] {
        let error = sqlx::query(
            "INSERT INTO job_enqueue_intents (
                job_type, payload, idempotency_key, stage, enqueue_request
             )
             VALUES ($1, '{}'::jsonb, $2, $3, '{}'::jsonb)",
        )
        .bind(JOB_TYPE.as_str())
        .bind(idempotency_key)
        .bind(stage)
        .execute(&pool)
        .await
        .expect_err("database constraint must reject Unicode-blank intent fields");
        let database_error = error
            .as_database_error()
            .expect("constraint failure must be a database error");
        assert_eq!(database_error.constraint(), Some(expected_constraint));
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn database_rejects_impossible_enqueue_intent_lifecycle_shapes() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_state_constraint", 2).await;
    record_postgres_server_version(&pool, "intent lifecycle state rejection").await;
    let payload = json!({"event": "state-constraint"});
    let outcome = record_intent(&pool, &payload, "state-constraint").await;

    for update in [
        "UPDATE job_enqueue_intents
         SET promotion_attempts = 1
         WHERE id = $1",
        "UPDATE job_enqueue_intents
         SET status = 'PROMOTED',
             promotion_attempts = 1,
             last_attempted_at = now()
         WHERE id = $1",
        "UPDATE job_enqueue_intents
         SET status = 'CONFLICTED',
             promotion_attempts = 1,
             last_attempted_at = now(),
             conflicted_at = now()
         WHERE id = $1",
        "UPDATE job_enqueue_intents
         SET promotion_attempts = 1,
             last_attempted_at = now(),
             last_error_code = '',
             last_error_message = 'message'
         WHERE id = $1",
    ] {
        let error = sqlx::query(update)
            .bind(outcome.intent_id)
            .execute(&pool)
            .await
            .expect_err("database must reject impossible intent lifecycle shape");
        assert_eq!(
            error
                .as_database_error()
                .expect("state rejection must be a database error")
                .constraint(),
            Some("chk_job_enqueue_intents_state_fields")
        );
    }

    let record = require_intent(&pool, None, outcome.intent_id).await;
    assert_eq!(record.state, JobEnqueueIntentState::InitialPending);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn duplicate_recording_does_not_wait_on_a_promoters_row_lock() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_lock_compatibility", 4).await;
    let payload = json!({"event": "lock-compatible"});
    let recorded = record_intent(&pool, &payload, "lock-compatible").await;

    let mut promotion_tx = pool.begin().await.expect("begin simulated promotion");
    sqlx::query("SELECT id FROM job_enqueue_intents WHERE id = $1 FOR NO KEY UPDATE")
        .bind(recorded.intent_id)
        .fetch_one(&mut *promotion_tx)
        .await
        .expect("hold the row lock used by promotion");

    let pool_clone = pool.clone();
    let retry = tokio::spawn(async move {
        let payload = json!({"event": "lock-compatible"});
        let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "lock-compatible");
        record_job_enqueue_intent(&pool_clone, &intent).await
    });
    let outcome = timeout(Duration::from_secs(1), retry)
        .await
        .expect("duplicate recording must not wait on a promoter's row lock")
        .expect("duplicate recording task must not panic")
        .expect("record duplicate intent during promotion claim");
    assert_eq!(outcome.intent_id, recorded.intent_id);
    assert_eq!(outcome.disposition, JobEnqueueIntentDisposition::Existing);

    promotion_tx
        .rollback()
        .await
        .expect("release simulated promotion lock");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn concurrent_uncommitted_recorders_converge_after_unique_key_wait() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_concurrent_recorders", 5).await;
    record_postgres_server_version(&pool, "concurrent intent recorder regression").await;
    let payload = json!({"event": "concurrent-recorder"});
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "concurrent-recorder-key");

    let mut first_tx = pool.begin().await.expect("begin first recorder");
    let first = record_job_enqueue_intent_tx(&mut first_tx, &intent)
        .await
        .expect("record uncommitted winning intent");
    assert_eq!(first.disposition, JobEnqueueIntentDisposition::Inserted);

    let second_pool = pool.clone();
    let second_recorder = tokio::spawn(async move {
        let payload = json!({"event": "concurrent-recorder"});
        let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "concurrent-recorder-key");
        let mut tx = second_pool.begin().await.expect("begin second recorder");
        let outcome = record_job_enqueue_intent_tx(&mut tx, &intent).await;
        if outcome.is_ok() {
            tx.commit().await.expect("commit second recorder");
        }
        outcome
    });

    wait_for_lock(
        &pool,
        &["%INSERT INTO job_enqueue_intents%"],
        "second recorder should wait for the uncommitted unique-key winner",
    )
    .await;

    first_tx.commit().await.expect("commit first recorder");
    let second = timeout(Duration::from_secs(2), second_recorder)
        .await
        .expect("second recorder should converge after the winner commits")
        .expect("second recorder task must not panic")
        .expect("record the existing intent");
    assert_eq!(second.intent_id, first.intent_id);
    assert_eq!(second.disposition, JobEnqueueIntentDisposition::Existing);
    assert_eq!(second.status(), JobEnqueueIntentStatus::Pending);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM job_enqueue_intents
             WHERE job_type = $1
               AND organization_id IS NULL
               AND idempotency_key = 'concurrent-recorder-key'",
        )
        .bind(JOB_TYPE.as_str())
        .fetch_one(&pool)
        .await
        .expect("count converged intent rows"),
        1
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn recording_retries_when_a_conflicting_intent_disappears_before_lookup() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_disappearing", 4).await;
    let payload = json!({"event": "disappearing-winner"});
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "disappearing-intent-key");
    let original = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("record original intent");

    sqlx::query("CREATE TABLE delete_conflicting_intent_once (armed boolean PRIMARY KEY)")
        .execute(&pool)
        .await
        .expect("create one-shot delete control");
    sqlx::query("INSERT INTO delete_conflicting_intent_once VALUES (true)")
        .execute(&pool)
        .await
        .expect("arm one-shot delete control");
    sqlx::query(
        "CREATE FUNCTION delete_conflicting_intent_once_for_test()
         RETURNS trigger
         LANGUAGE plpgsql
         AS $$
         BEGIN
             IF EXISTS (SELECT 1 FROM delete_conflicting_intent_once WHERE armed) THEN
                 DELETE FROM job_enqueue_intents
                 WHERE idempotency_key = 'disappearing-intent-key';
                 DELETE FROM delete_conflicting_intent_once WHERE armed;
             END IF;
             RETURN NULL;
         END;
         $$",
    )
    .execute(&pool)
    .await
    .expect("create one-shot disappearing-intent function");
    sqlx::query(
        "CREATE TRIGGER trg_delete_conflicting_intent_once_for_test
         AFTER INSERT ON job_enqueue_intents
         FOR EACH STATEMENT
         EXECUTE FUNCTION delete_conflicting_intent_once_for_test()",
    )
    .execute(&pool)
    .await
    .expect("create one-shot disappearing-intent trigger");

    let retried = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("retry after conflicting intent disappears");
    assert_eq!(retried.disposition, JobEnqueueIntentDisposition::Inserted);
    assert_ne!(retried.intent_id, original.intent_id);
    assert_eq!(retried.status(), JobEnqueueIntentStatus::Pending);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM job_enqueue_intents
             WHERE idempotency_key = 'disappearing-intent-key'"
        )
        .fetch_one(&pool)
        .await
        .expect("count replacement intent"),
        1
    );

    teardown_ephemeral_pool(pool, database).await;
}
