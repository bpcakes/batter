use std::fmt;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobEventType, JobStage, JobStatus, JobType};
use runledger_postgres::jobs::{
    JobCompletionUpdate, JobEnqueue, JobLeaseIdentity, cancel_job, claim_jobs,
    claim_jobs_for_types, claim_prestart_jobs, claim_prestart_jobs_for_types,
    complete_job_success_for_lease, enqueue_job, enqueue_job_with_execution_resource,
    get_job_by_id, heartbeat_job_for_lease, list_job_events, reap_expired_leases_with_diagnostics,
    release_unstarted_job_claim,
};
use runledger_postgres::{
    DbPool, Error, JobLeaseDecodeError, JobLeaseTimestampField, QueryErrorCategory,
};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

mod support;

const JOB_TYPE: &str = "jobs.test.lease_isolation";
const SECRET_MARKER: &str = "SUPER_SECRET_ISOLATION_TOKEN_987654";

/// Read-only PostgreSQL 18 rollout gate matching Rust `str::trim().is_empty()`
/// whitespace semantics on persisted `LEASED` rows.
const WHITESPACE_OWNER_ROLLOUT_GATE_SQL: &str = "SELECT COUNT(*)
     FROM job_queue
     WHERE status = 'LEASED'
       AND (
           worker_id IS NULL
           OR worker_id !~ U&'[^[:space:]\\00A0\\0085\\1680\\2000-\\200A\\2028\\2029\\202F\\205F\\3000]'
       )";

/// Audited operator remediation query that relabels ONLY already-expired,
/// fenced whitespace-only `LEASED` rows so strict reapers can reclaim them
/// cleanly without weakening worker fencing.
const WHITESPACE_OWNER_REMEDIATION_SQL: &str = "WITH repaired AS (
        UPDATE job_queue
        SET worker_id = 'legacy-blank-owner-remediation',
            reap_deferred_until = NULL,
            updated_at = now()
        WHERE status = 'LEASED'
          AND lease_expires_at IS NOT NULL
          AND lease_expires_at < clock_timestamp()
          AND (
              worker_id IS NULL
              OR worker_id !~ U&'[^[:space:]\\00A0\\0085\\1680\\2000-\\200A\\2028\\2029\\202F\\205F\\3000]'
          )
        RETURNING id, run_number, attempt
     )
     UPDATE job_attempts ja
     SET worker_id = 'legacy-blank-owner-remediation'
     FROM repaired r
     WHERE ja.job_id = r.id
       AND ja.run_number = r.run_number
       AND ja.attempt = r.attempt
       AND ja.finished_at IS NULL
       AND ja.worker_id !~ U&'[^[:space:]\\00A0\\0085\\1680\\2000-\\200A\\2028\\2029\\202F\\205F\\3000]'";

#[derive(Clone, Default)]
struct CapturedLogs {
    entries: Arc<Mutex<Vec<String>>>,
}

impl CapturedLogs {
    fn snapshot(&self) -> Vec<String> {
        self.entries
            .lock()
            .expect("captured log lock poisoned")
            .clone()
    }
}

struct FieldRecorder(String);

impl Visit for FieldRecorder {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push_str(&format!(" {}={value}", field.name()));
    }
}

impl Subscriber for CapturedLogs {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut recorder = FieldRecorder(format!("[{}]", event.metadata().level()));
        event.record(&mut recorder);
        self.entries
            .lock()
            .expect("captured log lock poisoned")
            .push(recorder.0);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

fn assert_lease_decode_error(error: Error, expected: JobLeaseDecodeError) {
    let Error::QueryError(query_error) = error else {
        panic!("expected QueryError, got {error:?}");
    };
    assert_eq!(query_error.category(), QueryErrorCategory::Internal);
    assert_eq!(query_error.code(), "job.invalid_persisted_lease_state");
    assert_eq!(query_error.lease_decode_error(), Some(expected));
    assert!(!query_error.to_string().contains(SECRET_MARKER));
    assert!(!format!("{query_error:?}").contains(SECRET_MARKER));
}

fn assert_lease_owner_mismatch(error: Error) {
    let Error::QueryError(query_error) = error else {
        panic!("expected QueryError, got {error:?}");
    };
    assert_eq!(query_error.code(), "job.lease_owner_mismatch");
}

async fn run_update(pool: &DbPool, sql: &'static str, job_id: Uuid) {
    sqlx::query(sql)
        .bind(job_id)
        .execute(pool)
        .await
        .expect("mutate job fixture");
}

async fn enqueue_with_priority(
    pool: &DbPool,
    priority: i32,
    resource_key: Option<&str>,
    payload: &Value,
) -> Uuid {
    let enqueue = JobEnqueue {
        job_type: JobType::new(JOB_TYPE),
        organization_id: None,
        payload,
        priority: Some(priority),
        max_attempts: Some(3),
        timeout_seconds: Some(30),
        next_run_at: None,
        idempotency_key: None,
        stage: Some(JobStage::Queued),
    };
    match resource_key {
        Some(key) => {
            enqueue_job_with_execution_resource(pool, &enqueue, key)
                .await
                .expect("enqueue resource job")
                .job_id
        }
        None => enqueue_job(pool, &enqueue).await.expect("enqueue job"),
    }
}

async fn claim_one(pool: &DbPool, worker_id: &str) -> runledger_postgres::jobs::ClaimedJob {
    claim_jobs(pool, worker_id, 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("expected one claimed job")
}

async fn assert_deferred_row_stays_fenced(pool: &DbPool, identity: JobLeaseIdentity<'_>) {
    let (status, lease_expired, reaper_retry_future): (String, bool, bool) = sqlx::query_as(
        "SELECT
            status::text,
            lease_expires_at < now(),
            reap_deferred_until > now()
         FROM job_queue
         WHERE id = $1",
    )
    .bind(identity.job_id())
    .fetch_one(pool)
    .await
    .expect("load deferred fencing columns");
    assert_eq!(status, "LEASED");
    assert!(
        lease_expired,
        "deferring a malformed row must keep lease_expires_at expired"
    );
    assert!(
        reaper_retry_future,
        "deferring a malformed row must postpone only reap_deferred_until"
    );

    assert_lease_owner_mismatch(
        heartbeat_job_for_lease(pool, identity, 30)
            .await
            .expect_err("deferred worker heartbeat must remain fenced"),
    );
    assert_lease_owner_mismatch(
        complete_job_success_for_lease(
            pool,
            identity,
            Some(&JobCompletionUpdate {
                output: None,
                checkpoint: None,
                progress_done: None,
                progress_total: None,
            }),
        )
        .await
        .expect_err("deferred worker completion must remain fenced"),
    );
}

#[tokio::test]
async fn reaper_deferral_keeps_expired_worker_fenced_and_isolates_out_of_range_timestamps() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_fencing_isolation", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({ "secret": SECRET_MARKER });

    // Seed an expired execution-resource claim so post-commit cleanup is verified.
    let stale_res_job = enqueue_with_priority(&pool, 10, Some("res-stale-cleanup"), &payload).await;
    let _ = claim_one(&pool, "worker-stale-res").await;
    cancel_job(&pool, None, stale_res_job, Some("cancel for cleanup"))
        .await
        .expect("cancel resource job");
    run_update(
        &pool,
        "UPDATE job_execution_resource_claims SET release_after = now() - interval '5 seconds' WHERE job_id = $1",
        stale_res_job,
    )
    .await;

    let mut malformed = Vec::new();
    for (label, sql, expected) in [
        (
            "worker-no-heartbeat",
            "UPDATE job_queue SET last_heartbeat_at = NULL, lease_expires_at = now() - interval '30 seconds' WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingHeartbeat,
        ),
        (
            "worker-no-attempt",
            "UPDATE job_queue SET lease_expires_at = now() - interval '25 seconds' WHERE id = $1",
            JobLeaseDecodeError::MissingAttemptRow,
        ),
        (
            "worker-neg-inf-expiry",
            "UPDATE job_queue SET lease_expires_at = '-infinity'::timestamptz WHERE id = $1",
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::LeaseExpiresAt,
            },
        ),
        (
            "worker-far-future-start",
            "UPDATE job_queue SET started_at = '290000-01-01T00:00:00Z'::timestamptz, lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::StartedAt,
            },
        ),
    ] {
        let id = enqueue_with_priority(&pool, 100, None, &payload).await;
        let claim = claim_one(&pool, label).await;
        assert_eq!(claim.id, id);
        if expected == JobLeaseDecodeError::MissingAttemptRow {
            run_update(&pool, "DELETE FROM job_attempts WHERE job_id = $1", id).await;
        }
        run_update(&pool, sql, id).await;
        malformed.push((claim, expected));
    }

    let healthy_id = enqueue_with_priority(&pool, 50, None, &payload).await;
    let healthy_claim = claim_one(&pool, "worker-healthy").await;
    assert_eq!(healthy_claim.id, healthy_id);
    run_update(
        &pool,
        "UPDATE job_queue SET lease_expires_at = now() - interval '10 seconds' WHERE id = $1",
        healthy_id,
    )
    .await;

    let result = reap_expired_leases_with_diagnostics(&pool, 10, 60_000)
        .await
        .expect("reaper must isolate malformed and out-of-range rows without panicking");
    assert_eq!(result.summary.processed, 1);
    assert_eq!(result.reaped_leases.len(), 1);
    assert_eq!(result.reaped_leases[0].job_id, healthy_id);
    assert_eq!(result.reaped_leases[0].worker_id.as_str(), "worker-healthy");
    assert_eq!(result.execution_resource_claims_released, 1);
    assert_eq!(result.deferred_row_error_count, malformed.len());

    for (claim, expected) in &malformed {
        let entry = result
            .deferred_row_errors
            .iter()
            .find(|err| err.job_id == claim.id)
            .expect("deferred error entry for malformed row");
        assert_eq!(entry.lease_decode_error, Some(*expected));
        assert!(!entry.error_message.contains(SECRET_MARKER));
        assert_deferred_row_stays_fenced(&pool, claim.identity()).await;
    }

    let immediate_follow_up = reap_expired_leases_with_diagnostics(&pool, 10, 60_000)
        .await
        .expect("second pass skips deferred rows");
    assert_eq!(immediate_follow_up.summary.processed, 0);
    assert_eq!(immediate_follow_up.deferred_row_error_count, 0);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_only_reports_the_retry_deadline_that_was_persisted() {
    let (pool, database) = setup_ephemeral_pool("reap_deferral_write", 3).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({});
    let malformed = enqueue_with_priority(&pool, 100, None, &payload).await;
    let healthy = enqueue_with_priority(&pool, 100, None, &payload).await;
    assert_eq!(
        claim_jobs(&pool, "owner", 60, 2)
            .await
            .expect("claim both jobs")
            .len(),
        2
    );
    run_update(
        &pool,
        "UPDATE job_queue SET lease_expires_at = NULL WHERE id = $1",
        malformed,
    )
    .await;
    run_update(
        &pool,
        "UPDATE job_queue SET lease_expires_at = now() - interval '1 second' WHERE id = $1",
        healthy,
    )
    .await;

    for (trigger, timing, deferrability, body) in [
        ("TRIGGER", "BEFORE", "", "RETURN NULL"),
        (
            "TRIGGER",
            "BEFORE",
            "",
            "NEW.reap_deferred_until := statement_timestamp(); RETURN NEW",
        ),
        (
            "TRIGGER",
            "AFTER",
            "",
            "UPDATE job_queue SET reap_deferred_until = NULL WHERE id = NEW.id; RETURN NULL",
        ),
        (
            "CONSTRAINT TRIGGER",
            "AFTER",
            "DEFERRABLE INITIALLY DEFERRED",
            "UPDATE job_queue SET reap_deferred_until = NULL WHERE id = NEW.id; RETURN NULL",
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE OR REPLACE FUNCTION disrupt_retry() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN {body}; END $$;
             CREATE {trigger} disrupt_retry {timing} UPDATE OF reap_deferred_until ON job_queue {deferrability}
             FOR EACH ROW WHEN (NEW.reap_deferred_until IS NOT NULL) EXECUTE FUNCTION disrupt_retry()"
        )))
        .execute(&pool)
        .await
        .expect("inject a failed retry write");
        let failure = reap_expired_leases_with_diagnostics(&pool, 1, 60_000).await;
        assert!(
            matches!(failure, Err(Error::QueryError(ref e)) if e.code() == "reaper.deferral_not_persisted"),
            "{failure:?}"
        );
        let deadline: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT reap_deferred_until FROM job_queue WHERE id = $1")
                .bind(malformed)
                .fetch_one(&pool)
                .await
                .expect("check rolled-back deadline");
        assert!(deadline.is_none());
        sqlx::query("DROP TRIGGER disrupt_retry ON job_queue")
            .execute(&pool)
            .await
            .expect("restore retry write");
    }
    let report = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
        .await
        .expect("defer malformed job");
    assert_eq!(report.deferred_row_errors[0].job_id, malformed);
    let next = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
        .await
        .expect("reap next due job");
    assert_eq!(next.reaped_leases[0].job_id, healthy);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn deferred_resource_owner_leaves_cleanup_capacity_for_quiesced_jobs() {
    let (pool, database) = setup_ephemeral_pool("postgres_deferred_resource_cleanup", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({});
    let deferred = enqueue_with_priority(&pool, 100, Some("deferred"), &payload).await;
    let owner = claim_one(&pool, "resource-owner").await;
    assert_eq!(owner.id, deferred);
    run_update(
        &pool,
        "UPDATE job_queue SET lease_expires_at = now() - interval '1 day',
                              last_heartbeat_at = NULL WHERE id = $1",
        deferred,
    )
    .await;

    let canceled = enqueue_with_priority(&pool, 100, Some("quiesced"), &payload).await;
    assert_eq!(claim_one(&pool, "canceling-owner").await.id, canceled);
    cancel_job(&pool, None, canceled, Some("cancel before expiry"))
        .await
        .expect("cancel resource job");
    run_update(
        &pool,
        "UPDATE job_execution_resource_claims SET release_after = now() - interval '1 second'
         WHERE job_id = $1 AND release_after IS NOT NULL",
        canceled,
    )
    .await;

    enqueue_with_priority(&pool, 200, Some("deferred"), &payload).await;
    let successor = enqueue_with_priority(&pool, 100, Some("quiesced"), &payload).await;
    let pass = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
        .await
        .expect("reap with one slot");
    assert!(pass.cleanup_errors.is_empty());
    assert_eq!(pass.deferred_row_errors.len(), 1);
    assert_eq!(pass.deferred_row_errors[0].job_id, deferred);
    assert_eq!(
        pass.deferred_row_errors[0].lease_decode_error,
        Some(JobLeaseDecodeError::LeasedMissingHeartbeat)
    );
    assert_eq!(pass.execution_resource_claims_released, 1);
    assert_deferred_row_stays_fenced(&pool, owner.identity()).await;
    assert_eq!(claim_one(&pool, "new-owner").await.id, successor);
    assert!(
        claim_jobs(&pool, "another-owner", 30, 1)
            .await
            .expect("poll for deferred resource")
            .is_empty()
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn claim_validates_pending_candidates_before_mutation_without_blocking_healthy_work() {
    let (pool, database) = setup_ephemeral_pool("postgres_claim_pending_validation", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({ "secret": SECRET_MARKER });

    let bad_owner_id = enqueue_with_priority(&pool, 300, None, &payload).await;
    sqlx::query("UPDATE job_queue SET worker_id = $2 WHERE id = $1")
        .bind(bad_owner_id)
        .bind(SECRET_MARKER)
        .execute(&pool)
        .await
        .expect("seed stale pending owner");

    let bad_finished_id = enqueue_with_priority(&pool, 290, None, &payload).await;
    run_update(
        &pool,
        "UPDATE job_queue SET finished_at = now() WHERE id = $1",
        bad_finished_id,
    )
    .await;

    let bad_next_run_id = enqueue_with_priority(&pool, 280, None, &payload).await;
    run_update(
        &pool,
        "UPDATE job_queue SET next_run_at = '-infinity'::timestamptz WHERE id = $1",
        bad_next_run_id,
    )
    .await;

    let bad_resource_id = enqueue_with_priority(&pool, 270, Some("shared-res"), &payload).await;
    sqlx::query("UPDATE job_queue SET worker_id = $2 WHERE id = $1")
        .bind(bad_resource_id)
        .bind(SECRET_MARKER)
        .execute(&pool)
        .await
        .expect("seed stale pending resource owner");

    let healthy_plain_id = enqueue_with_priority(&pool, 100, None, &payload).await;
    let healthy_resource_id = enqueue_with_priority(&pool, 90, Some("shared-res"), &payload).await;

    let logs = CapturedLogs::default();
    let first_claim = claim_jobs(&pool, "worker-healthy-claim", 30, 1)
        .with_subscriber(logs.clone())
        .await
        .expect("healthy job must still be claimed with limit=1");
    assert_eq!(first_claim.len(), 1);
    assert_eq!(first_claim[0].id, healthy_plain_id);

    let captured = logs.snapshot().join("\n");
    assert!(captured.contains(&bad_owner_id.to_string()), "{captured}");
    assert!(
        captured.contains(&bad_finished_id.to_string()),
        "{captured}"
    );
    assert!(
        captured.contains(&bad_next_run_id.to_string()),
        "{captured}"
    );
    assert!(captured.contains("PendingHasLeaseOwner"), "{captured}");
    assert!(captured.contains("PendingHasFinishedAt"), "{captured}");
    assert!(captured.contains("TimestampOutOfRange"), "{captured}");
    assert!(
        !captured.contains(SECRET_MARKER),
        "logs leaked secret: {captured}"
    );

    let second_claim = claim_jobs(&pool, "worker-healthy-claim", 30, 1)
        .await
        .expect("resource-bound healthy job must not be blocked by malformed resource peer");
    assert_eq!(second_claim.len(), 1);
    assert_eq!(second_claim[0].id, healthy_resource_id);

    // Verify all malformed PENDING rows remained completely untouched.
    for id in [
        bad_owner_id,
        bad_finished_id,
        bad_next_run_id,
        bad_resource_id,
    ] {
        let (status, attempt, attempt_rows): (String, i32, i64) = sqlx::query_as(
            "SELECT jq.status::text, jq.attempt,
                    (SELECT COUNT(*) FROM job_attempts ja WHERE ja.job_id = jq.id)
             FROM job_queue jq WHERE jq.id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("verify untouched malformed row");
        assert_eq!(status, "PENDING");
        assert_eq!(attempt, 0);
        assert_eq!(attempt_rows, 0);
    }

    // Once only malformed PENDING rows remain, claim reports the typed decode error.
    let err = claim_jobs(&pool, "worker-healthy-claim", 30, 1)
        .await
        .expect_err("queue containing only malformed pending rows must return decode error");
    assert_lease_decode_error(err, JobLeaseDecodeError::PendingHasLeaseOwner);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn release_unstarted_job_claim_rejects_prestart_legacy_running_event_and_missing_attempt() {
    let (pool, database) = setup_ephemeral_pool("postgres_release_attempt_classification", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({ "secret": SECRET_MARKER });

    let legacy_id = enqueue_with_priority(&pool, 100, None, &payload).await;
    let claim = claim_prestart_jobs(&pool, "worker-prestart-release", 30, 1)
        .await
        .expect("claim prestart job")
        .pop()
        .expect("claimed job");
    assert_eq!(claim.id, legacy_id);

    sqlx::query(
        "INSERT INTO job_events (job_id, run_number, attempt, event_type, stage, payload)
         VALUES ($1, $2, $3, 'STAGE_CHANGED', 'running', '{}'::jsonb)",
    )
    .bind(claim.id)
    .bind(claim.run_number)
    .bind(claim.attempt())
    .execute(&pool)
    .await
    .expect("insert legacy running event");

    let err = release_unstarted_job_claim(&pool, claim.identity(), "SHUTDOWN", 0)
        .await
        .expect_err("matching owner must not release a prestart attempt with legacy running event");
    assert_lease_decode_error(err, JobLeaseDecodeError::PrestartAttemptHasLegacyStartEvent);

    let after = get_job_by_id(&pool, None, claim.id)
        .await
        .expect("load job")
        .expect("job exists");
    assert_eq!(after.status(), JobStatus::Leased);
    assert_eq!(after.attempt(), 1);
    let attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_attempts WHERE job_id = $1")
        .bind(claim.id)
        .fetch_one(&pool)
        .await
        .expect("count attempts");
    assert_eq!(attempts, 1, "attempt row must not be deleted on rejection");
    assert!(
        list_job_events(&pool, None, claim.id, 20, None)
            .await
            .expect("list events")
            .iter()
            .all(|ev| ev.event_type != JobEventType::Requeued),
        "no REQUEUED event may be recorded on rejection"
    );

    let missing_attempt_id = enqueue_with_priority(&pool, 90, None, &payload).await;
    let missing_claim = claim_prestart_jobs(&pool, "worker-prestart-missing", 30, 1)
        .await
        .expect("claim second prestart job")
        .pop()
        .expect("claimed second job");
    assert_eq!(missing_claim.id, missing_attempt_id);
    run_update(
        &pool,
        "DELETE FROM job_attempts WHERE job_id = $1",
        missing_attempt_id,
    )
    .await;

    let err = release_unstarted_job_claim(&pool, missing_claim.identity(), "SHUTDOWN", 0)
        .await
        .expect_err("matching owner must reject missing attempt row");
    assert_lease_decode_error(err, JobLeaseDecodeError::MissingAttemptRow);

    teardown_ephemeral_pool(pool, database).await;
}

async fn seed_pre_cutover_whitespace_leases(pool: &DbPool, payload: &Value) -> (Uuid, Uuid) {
    // Ordinary jobs (without execution_resource_key) previously accepted
    // non-space whitespace worker_ids (such as tab or NBSP) past the baseline
    // space-only trim(worker_id) check; job_execution_resource_claims already
    // enforced the stricter Unicode non-whitespace check.
    let tab_id = enqueue_with_priority(pool, 100, None, payload).await;
    let _ = claim_one(pool, "seed-tab").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "UPDATE job_attempts SET worker_id = E'\\t' WHERE job_id = '{tab_id}';
         UPDATE job_queue SET worker_id = E'\\t', lease_expires_at = now() - interval '30 seconds' WHERE id = '{tab_id}';"
    )))
    .execute(pool)
    .await
    .expect("simulate pre-cutover tab owner");

    let nbsp_id = enqueue_with_priority(pool, 90, None, payload).await;
    let _ = claim_one(pool, "seed-nbsp").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "UPDATE job_attempts SET worker_id = U&'\\00A0' WHERE job_id = '{nbsp_id}';
         UPDATE job_queue SET worker_id = U&'\\00A0', lease_expires_at = now() - interval '30 seconds' WHERE id = '{nbsp_id}';"
    )))
    .execute(pool)
    .await
    .expect("simulate pre-cutover NBSP owner");

    let _healthy_live_id = enqueue_with_priority(pool, 50, None, payload).await;
    let _ = claim_one(pool, "worker-healthy-live").await;
    (tab_id, nbsp_id)
}

#[tokio::test]
async fn staged_cutover_detects_and_recovers_pre_cutover_whitespace_worker_ids() {
    let (pool, database) = setup_ephemeral_pool("postgres_whitespace_owner_cutover", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({ "case": "staged-cutover" });
    let types = [JobType::new(JOB_TYPE)];

    // Stage 1: Upgraded claim writers reject every whitespace-only worker_id upfront.
    for blank in ["\t", "\n", "\u{00A0}"] {
        for result in [
            claim_jobs(&pool, blank, 30, 1).await,
            claim_jobs_for_types(&pool, blank, 30, 1, &types).await,
            claim_prestart_jobs(&pool, blank, 30, 1).await,
            claim_prestart_jobs_for_types(&pool, blank, 30, 1, &types).await,
        ] {
            let Error::QueryError(error) = result.expect_err("blank worker_id must be rejected")
            else {
                panic!("expected QueryError");
            };
            assert_eq!(error.category(), QueryErrorCategory::Validation);
            assert_eq!(error.code(), "job.invalid_worker_id");
        }
    }

    let (tab_id, nbsp_id) = seed_pre_cutover_whitespace_leases(&pool, &payload).await;

    // Stage 2: Read-only PG18 rollout gate detects both whitespace owners and ignores healthy live leases.
    let gate_before: i64 = sqlx::query_scalar(WHITESPACE_OWNER_ROLLOUT_GATE_SQL)
        .fetch_one(&pool)
        .await
        .expect("run rollout gate before remediation");
    assert_eq!(gate_before, 2);

    // Before remediation, strict reaper defers both (keeping them fenced) and cancel rejects them.
    let pre_reap = reap_expired_leases_with_diagnostics(&pool, 10, 60_000)
        .await
        .expect("strict reaper defers pre-cutover blank owners");
    assert_eq!(pre_reap.summary.processed, 0);
    assert_eq!(pre_reap.deferred_row_error_count, 2);
    assert!(
        pre_reap
            .deferred_row_errors
            .iter()
            .all(|e| e.lease_decode_error == Some(JobLeaseDecodeError::LeasedBlankOwner))
    );
    assert_lease_decode_error(
        cancel_job(&pool, None, tab_id, Some("cancel"))
            .await
            .expect_err("cancel rejects blank owner"),
        JobLeaseDecodeError::LeasedBlankOwner,
    );

    // Audited remediation relabels expired fenced leases without extending lease_expires_at.
    sqlx::query(WHITESPACE_OWNER_REMEDIATION_SQL)
        .execute(&pool)
        .await
        .expect("run audited expired-owner remediation");

    let gate_after: i64 = sqlx::query_scalar(WHITESPACE_OWNER_ROLLOUT_GATE_SQL)
        .fetch_one(&pool)
        .await
        .expect("run rollout gate after remediation");
    assert_eq!(gate_after, 0);

    // Confirm remediated rows remain fenced (lease_expires_at < now()) until reaped.
    let still_expired: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM job_queue
         WHERE id = ANY($1) AND status = 'LEASED' AND lease_expires_at < now()",
    )
    .bind([tab_id, nbsp_id].as_slice())
    .fetch_one(&pool)
    .await
    .expect("check remediated fencing");
    assert_eq!(still_expired, 2);

    // Stage 3: Strict reaper reclaims both remediated jobs cleanly with full audit trail.
    let post_reap = reap_expired_leases_with_diagnostics(&pool, 10, 1)
        .await
        .expect("strict reaper recovers remediated jobs");
    assert_eq!(post_reap.summary.processed, 2);
    assert_eq!(post_reap.deferred_row_error_count, 0);
    assert!(
        post_reap
            .reaped_leases
            .iter()
            .all(|r| r.worker_id == "legacy-blank-owner-remediation")
    );

    for id in [tab_id, nbsp_id] {
        let job = get_job_by_id(&pool, None, id)
            .await
            .expect("load recovered job")
            .expect("job exists");
        assert_eq!(job.status(), JobStatus::Pending);
        let closed_attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM job_attempts WHERE job_id = $1 AND finished_at IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("count closed attempts");
        assert_eq!(closed_attempts, 1);
        let _: DateTime<Utc> = job.next_run_at().expect("reaped job has next_run_at");
    }

    teardown_ephemeral_pool(pool, database).await;
}
