use chrono::{DateTime, Utc};
use runledger_core::jobs::{
    JobEventType, JobStage, JobStatus, JobType, StepKey, WorkflowRunEnqueueBuilder,
    WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    ClaimedJob, JobDefinitionUpsert, JobEnqueue, JobOrdinaryProgressUpdate, JobQueueRecord,
    JobRunningUpdate, ReapedLeaseDisposition, claim_jobs_for_types, enqueue_job,
    enqueue_workflow_run, get_job_by_id, heartbeat_job_for_lease, list_job_events,
    list_workflow_steps, mark_job_running_for_lease, reap_expired_leases_with_diagnostics,
    update_job_ordinary_progress_for_lease, upsert_job_definition_tx,
};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Uuid;
use tokio::time::{Duration, sleep};

const WORKFLOW_JOB_TYPE: &str = "jobs.test.reaper_deferred_error.workflow";
const HEALTHY_JOB_TYPE: &str = "jobs.test.reaper_deferred_error.healthy";
const DIRECT_RUNNING_JOB_TYPE: &str = "jobs.test.reaper_direct_running_no_renewal";
const EQUAL_HEARTBEAT_JOB_TYPE: &str = "jobs.test.reaper_equal_heartbeat_started";
const HEARTBEAT_PROGRESS_JOB_TYPE: &str = "jobs.test.reaper_heartbeat_after_progress";
const WORKFLOW_TYPE: &str = "workflow.test.reaper_deferred_error";
const WORKFLOW_RUN_RELEASE_LOCK_NAMESPACE: u64 = 0x7275_6e6c_9e37_79b9;

fn workflow_run_release_lock_key(workflow_run_id: Uuid) -> i64 {
    let value = workflow_run_id.as_u128();
    let folded = (value >> 64) as u64 ^ value as u64 ^ WORKFLOW_RUN_RELEASE_LOCK_NAMESPACE;
    folded as i64
}

async fn register_job_definition(pool: &DbPool, job_type: JobType<'static>, max_attempts: i32) {
    let mut tx = pool.begin().await.expect("begin setup tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type,
            version: 1,
            max_attempts,
            default_timeout_seconds: 60,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit setup tx");
}

async fn enqueue_workflow_job(pool: &DbPool) -> (Uuid, Uuid) {
    let payload = json!({ "case": "workflow-row-error" });
    let metadata = json!({});
    let root = WorkflowStepEnqueueBuilder::new(
        StepKey::new("root"),
        JobType::new(WORKFLOW_JOB_TYPE),
        &payload,
    )
    .max_attempts(1)
    .try_build()
    .expect("build root step");
    let workflow = WorkflowRunEnqueueBuilder::new(WorkflowType::new(WORKFLOW_TYPE), &metadata)
        .step(root)
        .try_build()
        .expect("build workflow");
    let run = enqueue_workflow_run(pool, &workflow)
        .await
        .expect("enqueue workflow");
    let root_job_id = list_workflow_steps(pool, None, run.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .find(|step| step.step_key.as_str() == "root")
        .and_then(|step| step.job_id)
        .expect("root job should be released");

    (run.id, root_job_id)
}

async fn enqueue_healthy_job(pool: &DbPool) -> Uuid {
    enqueue_job(
        pool,
        &JobEnqueue {
            job_type: JobType::new(HEALTHY_JOB_TYPE),
            organization_id: None,
            payload: &json!({ "case": "healthy-row" }),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: None,
        },
    )
    .await
    .expect("enqueue healthy job")
}

async fn claim_one(pool: &DbPool, worker_id: &str, job_type: JobType<'static>) -> ClaimedJob {
    claim_jobs_for_types(pool, worker_id, 30, 1, &[job_type])
        .await
        .expect("claim job")
        .pop()
        .expect("one job should be claimed")
}

async fn expire_leases(pool: &DbPool, failed_job_id: Uuid, healthy_job_id: Uuid) {
    sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = CASE
            WHEN id = $1 THEN now() - interval '20 seconds'
            ELSE now() - interval '10 seconds'
         END
         WHERE id IN ($1, $2)",
    )
    .bind(failed_job_id)
    .bind(healthy_job_id)
    .execute(pool)
    .await
    .expect("expire leases");
}

async fn expire_lease(pool: &DbPool, job_id: Uuid) {
    sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = now() - interval '10 seconds'
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .expect("expire lease");
}

async fn clear_execution_started_marker(pool: &DbPool, claim: &JobQueueRecord) {
    let result = sqlx::query(
        "UPDATE job_attempts
         SET execution_started_persisted_at = NULL
         WHERE job_id = $1
           AND run_number = $2
           AND attempt = $3",
    )
    .bind(claim.id)
    .bind(claim.run_number)
    .bind(claim.attempt())
    .execute(pool)
    .await
    .expect("clear execution-start marker to simulate a legacy direct claim");
    assert_eq!(result.rows_affected(), 1);
}

fn equal_heartbeat_timestamp() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .expect("fixed timestamp should parse")
        .with_timezone(&Utc)
}

async fn persist_running_with_equal_heartbeat_and_started_at(
    pool: &DbPool,
    claim: &JobQueueRecord,
    timestamp: DateTime<Utc>,
) {
    let mut tx = pool.begin().await.expect("begin equal heartbeat tx");

    let queue_result = sqlx::query(
        "UPDATE job_queue
         SET stage = 'running',
             last_heartbeat_at = $4,
             updated_at = $4
         WHERE id = $1
           AND run_number = $2
           AND attempt = $3",
    )
    .bind(claim.id)
    .bind(claim.run_number)
    .bind(claim.attempt())
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .expect("set equal queue heartbeat");
    assert_eq!(queue_result.rows_affected(), 1);

    let attempt_result = sqlx::query(
        "UPDATE job_attempts
         SET execution_started_persisted_at = $4
         WHERE job_id = $1
           AND run_number = $2
           AND attempt = $3",
    )
    .bind(claim.id)
    .bind(claim.run_number)
    .bind(claim.attempt())
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .expect("set equal execution started marker");
    assert_eq!(attempt_result.rows_affected(), 1);

    tx.commit().await.expect("commit equal heartbeat tx");
}

async fn load_job(pool: &DbPool, job_id: Uuid) -> JobQueueRecord {
    get_job_by_id(pool, None, job_id)
        .await
        .expect("load job")
        .expect("job exists")
}

async fn event_types(pool: &DbPool, job_id: Uuid) -> Vec<JobEventType> {
    list_job_events(pool, None, job_id, 10, None)
        .await
        .expect("list job events")
        .into_iter()
        .map(|event| event.event_type)
        .collect()
}

#[tokio::test]
async fn expired_lease_reaper_reports_deferred_row_error_and_continues_batch() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_deferred_row_error", 2).await;
    register_job_definition(&pool, JobType::new(WORKFLOW_JOB_TYPE), 3).await;
    register_job_definition(&pool, JobType::new(HEALTHY_JOB_TYPE), 3).await;

    let (workflow_run_id, failed_job_id) = enqueue_workflow_job(&pool).await;
    let healthy_job_id = enqueue_healthy_job(&pool).await;
    let failed_claim = claim_one(
        &pool,
        "worker-reaper-row-error",
        JobType::new(WORKFLOW_JOB_TYPE),
    )
    .await;
    let healthy_claim = claim_one(
        &pool,
        "worker-reaper-healthy",
        JobType::new(HEALTHY_JOB_TYPE),
    )
    .await;
    assert_eq!(failed_claim.id, failed_job_id);
    assert_eq!(healthy_claim.id, healthy_job_id);
    expire_leases(&pool, failed_job_id, healthy_job_id).await;

    let mut release_lock_tx = pool.begin().await.expect("begin release lock tx");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(workflow_run_release_lock_key(workflow_run_id))
        .execute(&mut *release_lock_tx)
        .await
        .expect("hold exclusive workflow release lock");

    let reaper_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect reaper pool");
    sqlx::query("SET lock_timeout = '100ms'")
        .execute(&reaper_pool)
        .await
        .expect("set short reaper lock timeout");

    const RETRY_MS: i32 = 50;
    let result = reap_expired_leases_with_diagnostics(&reaper_pool, 2, RETRY_MS)
        .await
        .expect("reap expired leases");

    release_lock_tx
        .rollback()
        .await
        .expect("release workflow lock");
    reaper_pool.close().await;

    assert_eq!(
        result.summary.processed, 1,
        "healthy row should still be processed"
    );
    assert!(result.summary.terminal_dead_lettered.is_empty());
    assert_eq!(result.deferred_row_error_count, 1);
    let deferred_error = result
        .deferred_row_errors
        .first()
        .expect("deferred row error should be sampled");
    assert_eq!(deferred_error.job_id, failed_job_id);
    assert_eq!(deferred_error.run_number, failed_claim.run_number);
    assert_eq!(deferred_error.attempt, failed_claim.attempt());
    assert_eq!(deferred_error.error_code, "workflow.release_conflict");
    assert_eq!(
        deferred_error.error_message,
        "Workflow step release conflicted with another workflow mutation."
    );
    assert_eq!(deferred_error.sqlstate.as_deref(), Some("55P03"));

    let deferred_job = load_job(&pool, failed_job_id).await;
    assert_eq!(deferred_job.status(), JobStatus::Leased);
    assert_eq!(deferred_job.attempt(), failed_claim.attempt());
    assert_eq!(deferred_job.owner(), failed_claim.owner());
    assert!(
        deferred_job.lease_expiry().expect("deferred lease") < Utc::now(),
        "deferring a failed row must keep its expired lease fenced instead of restoring worker authority"
    );
    // The trigger records transaction start in updated_at. The advisory lock
    // consumed at least 100 ms before the reaper could grant the retry interval.
    // Compare persisted times so a slow reader cannot miss a short deadline.
    let delay_after_wait: bool = sqlx::query_scalar(
        "SELECT reap_deferred_until BETWEEN
             updated_at + interval '100 milliseconds' + $2 * interval '1 millisecond'
             AND clock_timestamp() + $2 * interval '1 millisecond'
         FROM job_queue WHERE id = $1",
    )
    .bind(failed_job_id)
    .bind(f64::from(RETRY_MS))
    .fetch_one(&pool)
    .await
    .expect("read stored retry interval");
    assert!(
        delay_after_wait,
        "lock preparation consumed the reaper retry delay"
    );
    let heartbeat_err =
        runledger_postgres::jobs::heartbeat_job_for_lease(&pool, failed_claim.identity(), 30)
            .await
            .expect_err("deferred expired worker must stay fenced");
    let runledger_postgres::Error::QueryError(query_err) = heartbeat_err else {
        panic!("expected query error for fenced worker heartbeat, got {heartbeat_err:?}");
    };
    assert_eq!(query_err.code(), "job.lease_owner_mismatch");
    assert_eq!(
        event_types(&pool, failed_job_id).await,
        [JobEventType::Enqueued, JobEventType::Leased]
    );

    let healthy_job = load_job(&pool, healthy_job_id).await;
    assert_eq!(healthy_job.status(), JobStatus::Pending);
    assert_eq!(healthy_job.attempt(), healthy_claim.attempt());
    assert!(healthy_job.lease_expiry().is_none());
    assert_eq!(
        event_types(&pool, healthy_job_id).await,
        [
            JobEventType::Enqueued,
            JobEventType::Leased,
            JobEventType::Failed,
            JobEventType::RetryScheduled,
        ]
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_reports_legacy_direct_running_without_renewal_heartbeat() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_direct_running", 4).await;
    register_job_definition(&pool, JobType::new(DIRECT_RUNNING_JOB_TYPE), 1).await;

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new(DIRECT_RUNNING_JOB_TYPE),
            organization_id: None,
            payload: &json!({ "case": "direct-running-no-renewal" }),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(JobStage::Queued),
        },
    )
    .await
    .expect("enqueue direct running job");
    let claim = claim_one(
        &pool,
        "worker-direct-running-no-renewal",
        JobType::new(DIRECT_RUNNING_JOB_TYPE),
    )
    .await;

    sleep(Duration::from_millis(5)).await;
    let checkpoint = json!({ "cursor": 900 });
    mark_job_running_for_lease(
        &pool,
        claim.identity(),
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: Some(&checkpoint),
        },
    )
    .await
    .expect("persist running stage for direct claim");

    let running = load_job(&pool, job_id).await;
    assert_eq!(running.stage, JobStage::Running);
    let (last_heartbeat_at, execution_started_persisted_at) =
        sqlx::query_as::<_, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "SELECT jq.last_heartbeat_at, ja.execution_started_persisted_at
             FROM job_queue jq
             JOIN job_attempts ja
               ON ja.job_id = jq.id
              AND ja.run_number = jq.run_number
              AND ja.attempt = jq.attempt
             WHERE jq.id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("load heartbeat and execution marker");
    let last_heartbeat_at = last_heartbeat_at.expect("claim should create initial heartbeat");
    let execution_started_persisted_at = execution_started_persisted_at
        .expect("RUNNING progress should mark execution started persisted");
    assert!(
        last_heartbeat_at < execution_started_persisted_at,
        "no renewal heartbeat should exist after RUNNING was persisted"
    );
    clear_execution_started_marker(&pool, &claim).await;

    expire_lease(&pool, job_id).await;
    let result = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
        .await
        .expect("reap expired direct running lease");
    assert_eq!(result.summary.processed, 1);
    assert_eq!(result.summary.terminal_dead_lettered.len(), 1);
    assert_eq!(result.summary.terminal_dead_lettered[0].job_id, job_id);
    assert_eq!(result.reaped_leases.len(), 1);
    assert_eq!(result.reaped_leases[0].job_id, job_id);
    assert_eq!(result.reaped_leases[0].failure.code, "job.lease_expired");
    assert_eq!(result.reaped_leases[0].checkpoint, Some(checkpoint));
    let ReapedLeaseDisposition::DeadLetteredTerminal { payload } =
        &result.reaped_leases[0].disposition
    else {
        panic!("terminal reaped lease should include dead-letter payload");
    };
    assert_eq!(payload, &json!({ "case": "direct-running-no-renewal" }));
    assert!(
        result.reaped_leases[0].started_without_renewal_heartbeat,
        "a direct-claimed RUNNING job without a renewal heartbeat should be reported"
    );

    let events = list_job_events(&pool, None, job_id, 20, None)
        .await
        .expect("list job events");
    let failed = events
        .iter()
        .find(|event| event.event_type == JobEventType::Failed)
        .expect("failed event should exist");
    assert_eq!(
        failed.payload.get("started_without_renewal_heartbeat"),
        Some(&json!(true))
    );
    let dead_lettered = events
        .iter()
        .find(|event| event.event_type == JobEventType::DeadLettered)
        .expect("dead-lettered event should exist");
    assert_eq!(
        dead_lettered
            .payload
            .get("started_without_renewal_heartbeat"),
        Some(&json!(true))
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_treats_equal_heartbeat_and_execution_started_as_without_renewal() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_equal_heartbeat", 4).await;
    register_job_definition(&pool, JobType::new(EQUAL_HEARTBEAT_JOB_TYPE), 1).await;

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new(EQUAL_HEARTBEAT_JOB_TYPE),
            organization_id: None,
            payload: &json!({ "case": "equal-heartbeat-started" }),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(JobStage::Queued),
        },
    )
    .await
    .expect("enqueue equal heartbeat job");
    let claim = claim_one(
        &pool,
        "worker-equal-heartbeat-started",
        JobType::new(EQUAL_HEARTBEAT_JOB_TYPE),
    )
    .await;
    let equal_at = equal_heartbeat_timestamp();
    persist_running_with_equal_heartbeat_and_started_at(&pool, &claim, equal_at).await;

    let (last_heartbeat_at, execution_started_persisted_at) =
        sqlx::query_as::<_, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "SELECT jq.last_heartbeat_at, ja.execution_started_persisted_at
             FROM job_queue jq
             JOIN job_attempts ja
               ON ja.job_id = jq.id
              AND ja.run_number = jq.run_number
              AND ja.attempt = jq.attempt
             WHERE jq.id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("load equal heartbeat and execution marker");
    assert_eq!(last_heartbeat_at, Some(equal_at));
    assert_eq!(execution_started_persisted_at, Some(equal_at));

    expire_lease(&pool, job_id).await;
    let result = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
        .await
        .expect("reap expired equal heartbeat lease");
    assert_eq!(result.summary.processed, 1);
    assert_eq!(result.summary.terminal_dead_lettered.len(), 1);
    assert_eq!(result.summary.terminal_dead_lettered[0].job_id, job_id);
    assert_eq!(result.reaped_leases.len(), 1);
    assert_eq!(result.reaped_leases[0].job_id, job_id);
    assert!(
        result.reaped_leases[0].started_without_renewal_heartbeat,
        "equal heartbeat and execution-start timestamps should not count as a renewal heartbeat"
    );

    let events = list_job_events(&pool, None, job_id, 20, None)
        .await
        .expect("list job events");
    let failed = events
        .iter()
        .find(|event| event.event_type == JobEventType::Failed)
        .expect("failed event should exist");
    assert_eq!(
        failed.payload.get("started_without_renewal_heartbeat"),
        Some(&json!(true))
    );
    let dead_lettered = events
        .iter()
        .find(|event| event.event_type == JobEventType::DeadLettered)
        .expect("dead-lettered event should exist");
    assert_eq!(
        dead_lettered
            .payload
            .get("started_without_renewal_heartbeat"),
        Some(&json!(true))
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_does_not_treat_progress_after_heartbeat_as_started_without_renewal() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_heartbeat_progress", 4).await;
    register_job_definition(&pool, JobType::new(HEARTBEAT_PROGRESS_JOB_TYPE), 1).await;

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new(HEARTBEAT_PROGRESS_JOB_TYPE),
            organization_id: None,
            payload: &json!({ "case": "heartbeat-then-progress" }),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(JobStage::Queued),
        },
    )
    .await
    .expect("enqueue heartbeat progress job");
    let claim = claim_one(
        &pool,
        "worker-heartbeat-then-progress",
        JobType::new(HEARTBEAT_PROGRESS_JOB_TYPE),
    )
    .await;

    mark_job_running_for_lease(
        &pool,
        claim.identity(),
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect("persist running stage");
    clear_execution_started_marker(&pool, &claim).await;
    heartbeat_job_for_lease(&pool, claim.identity(), 30)
        .await
        .expect("heartbeat running job");

    sleep(Duration::from_millis(5)).await;
    update_job_ordinary_progress_for_lease(
        &pool,
        claim.identity(),
        &JobOrdinaryProgressUpdate {
            progress_done: Some(1),
            progress_total: Some(10),
            checkpoint: None,
        },
    )
    .await
    .expect("persist progress after heartbeat");
    expire_lease(&pool, job_id).await;

    let result = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
        .await
        .expect("reap expired heartbeat progress lease");
    assert_eq!(result.summary.processed, 1);
    assert_eq!(result.summary.terminal_dead_lettered.len(), 1);
    assert_eq!(result.reaped_leases.len(), 1);
    assert_eq!(result.reaped_leases[0].job_id, job_id);
    assert!(
        !result.reaped_leases[0].started_without_renewal_heartbeat,
        "a renewal heartbeat after RUNNING was persisted should clear started_without_renewal_heartbeat"
    );

    let events = list_job_events(&pool, None, job_id, 20, None)
        .await
        .expect("list job events");
    let failed = events
        .iter()
        .find(|event| event.event_type == JobEventType::Failed)
        .expect("failed event should exist");
    assert_eq!(
        failed.payload.get("started_without_renewal_heartbeat"),
        Some(&json!(false))
    );
    let dead_lettered = events
        .iter()
        .find(|event| event.event_type == JobEventType::DeadLettered)
        .expect("dead-lettered event should exist");
    assert_eq!(
        dead_lettered
            .payload
            .get("started_without_renewal_heartbeat"),
        Some(&json!(false))
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_late_limit_one_pass_reaps_healthy_work_before_retrying_a_malformed_row() {
    use runledger_postgres::{JobLeaseDecodeError, JobLeaseTimestampField};

    let (pool, database) = setup_ephemeral_pool("reaper_due_order", 3).await;
    let kind = JobType::new(HEALTHY_JOB_TYPE);
    register_job_definition(&pool, kind, 3).await;
    let malformed = enqueue_healthy_job(&pool).await;
    claim_one(&pool, "older", kind).await;
    let healthy = enqueue_healthy_job(&pool).await;
    claim_one(&pool, "younger", kind).await;
    expire_leases(&pool, malformed, healthy).await;
    sqlx::query("UPDATE job_queue SET next_run_at = 'infinity' WHERE id = $1")
        .bind(malformed)
        .execute(&pool)
        .await
        .expect("seed unreadable schedule");
    let report = reap_expired_leases_with_diagnostics(&pool, 1, 1)
        .await
        .expect("first pass");
    let [error] = report.deferred_row_errors.as_slice() else {
        panic!("expected one deferral")
    };
    assert_eq!(error.job_id, malformed);
    assert_eq!(
        error.lease_decode_error,
        Some(JobLeaseDecodeError::TimestampOutOfRange {
            field: JobLeaseTimestampField::NextRunAt
        })
    );
    sqlx::query(
        "SELECT pg_sleep(GREATEST(0, EXTRACT(EPOCH FROM reap_deferred_until - clock_timestamp()))::float8)
         FROM job_queue WHERE id = $1",
    )
    .bind(malformed)
    .execute(&pool)
    .await
    .expect("wait until retry is eligible again");
    let second = reap_expired_leases_with_diagnostics(&pool, 1, 1)
        .await
        .expect("late pass");
    assert_eq!(second.deferred_row_error_count, 0);
    assert_eq!(second.summary.processed, 1);
    assert_eq!(load_job(&pool, healthy).await.status(), JobStatus::Pending);
    let retry = reap_expired_leases_with_diagnostics(&pool, 1, 1)
        .await
        .expect("retry malformed row");
    assert_eq!(retry.deferred_row_errors[0].job_id, malformed);
    assert_eq!(
        retry.deferred_row_errors[0].lease_decode_error,
        error.lease_decode_error
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn only_a_leased_job_can_hold_a_finite_deferral_until_its_status_changes() {
    use runledger_postgres::jobs::{JobLeaseState, ReapEligibility};

    let (pool, database) = setup_ephemeral_pool("reaper_deferral_state", 2).await;
    let kind = JobType::new(HEALTHY_JOB_TYPE);
    register_job_definition(&pool, kind, 3).await;
    let id = enqueue_healthy_job(&pool).await;
    let defer = |value: &'static str| {
        sqlx::query(
            "UPDATE job_queue SET reap_deferred_until = $2::text::timestamptz WHERE id = $1",
        )
        .bind(id)
        .bind(value)
        .execute(&pool)
    };
    let constraint = |error: sqlx::Error| {
        assert_eq!(
            error.as_database_error().and_then(|e| e.constraint()),
            Some("chk_job_queue_reap_deferral")
        );
    };
    constraint(defer("2030-01-01 UTC").await.expect_err("pending deferral"));
    claim_one(&pool, "worker", kind).await;
    for value in [
        "infinity",
        "-infinity",
        "262143-01-01 UTC",
        "270000-01-01 UTC",
    ] {
        constraint(defer(value).await.expect_err("unrepresentable deadline"));
    }
    defer("2030-01-01 UTC").await.expect("store lease deadline");
    sqlx::query("UPDATE job_queue SET status = status WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .expect("same status");
    assert!(matches!(
        load_job(&pool, id).await.lease,
        JobLeaseState::Leased {
            reap_eligibility: ReapEligibility::DeferredUntil(_),
            ..
        }
    ));
    // A writer using only pre-upgrade columns can retire the lease.
    sqlx::query(
        "UPDATE job_queue SET status = 'PENDING', worker_id = NULL,
                 lease_expires_at = NULL, last_heartbeat_at = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("retire the old lease");
    let reclaimed = claim_one(&pool, "worker", kind).await;
    assert!(matches!(
        reclaimed.lease,
        JobLeaseState::Leased {
            reap_eligibility: ReapEligibility::OnExpiry,
            ..
        }
    ));
    teardown_ephemeral_pool(pool, database).await;
}
