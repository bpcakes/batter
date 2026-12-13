use crate::support;

use chrono::{DateTime, Utc};
use runledger_core::jobs::{
    JobEventType, JobStage, JobStatus, JobType, StepKey, WorkflowRunEnqueueBuilder,
    WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobDefinitionUpsert, JobEnqueue, JobOrdinaryProgressUpdate, JobQueueRecord, JobRunningUpdate,
    ReapedLeaseDisposition, ReapedLeaseRecord, claim_jobs_for_types, enqueue_job,
    enqueue_workflow_run, heartbeat_job, list_job_events, list_workflow_steps, mark_job_running,
    reap_expired_leases_with_diagnostics, update_job_ordinary_progress,
};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Uuid;
use tokio::time::{Duration, sleep};

use support::{
    enqueue_test_job, event_types, expire_lease, load_job, register_definition,
    register_test_job_definition, test_job, test_job_definition,
};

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
    enqueue_test_job(
        pool,
        HEALTHY_JOB_TYPE,
        None,
        &json!({ "case": "healthy-row" }),
    )
    .await
}

async fn claim_one(pool: &DbPool, worker_id: &str, job_type: JobType<'static>) -> JobQueueRecord {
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
    .bind(claim.attempt)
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
    .bind(claim.attempt)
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
    .bind(claim.attempt)
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .expect("set equal execution started marker");
    assert_eq!(attempt_result.rows_affected(), 1);

    tx.commit().await.expect("commit equal heartbeat tx");
}

#[tokio::test]
async fn expired_lease_reaper_reports_deferred_row_error_and_continues_batch() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_deferred_row_error", 2).await;
    register_test_job_definition(&pool, WORKFLOW_JOB_TYPE).await;
    register_test_job_definition(&pool, HEALTHY_JOB_TYPE).await;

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

    let result = reap_expired_leases_with_diagnostics(&reaper_pool, 2, 60_000)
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
    assert_eq!(deferred_error.attempt, failed_claim.attempt);
    assert_eq!(deferred_error.error_code, "workflow.release_conflict");
    assert_eq!(
        deferred_error.error_message,
        "Workflow step release conflicted with another workflow mutation."
    );
    assert_eq!(deferred_error.sqlstate.as_deref(), Some("55P03"));

    let deferred_job = load_job(&pool, failed_job_id).await;
    assert_eq!(deferred_job.status, JobStatus::Leased);
    assert_eq!(deferred_job.attempt, failed_claim.attempt);
    assert_eq!(deferred_job.worker_id, failed_claim.worker_id);
    assert!(
        deferred_job.lease_expires_at.expect("deferred lease") > Utc::now(),
        "failed row should be pushed out of the immediate expired-lease window"
    );
    assert_eq!(
        event_types(&pool, failed_job_id).await,
        [JobEventType::Enqueued, JobEventType::Leased]
    );

    let healthy_job = load_job(&pool, healthy_job_id).await;
    assert_eq!(healthy_job.status, JobStatus::Pending);
    assert_eq!(healthy_job.attempt, healthy_claim.attempt);
    assert!(healthy_job.lease_expires_at.is_none());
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

async fn claim_single_attempt(pool: &DbPool, job_type: &'static str, case: &str) -> JobQueueRecord {
    register_definition(
        pool,
        &JobDefinitionUpsert {
            max_attempts: 1,
            ..test_job_definition(job_type)
        },
    )
    .await;
    let job_type = JobType::new(job_type);
    let job_id = enqueue_job(
        pool,
        &JobEnqueue {
            stage: Some(JobStage::Queued),
            ..test_job(job_type, &json!({ "case": case }))
        },
    )
    .await
    .expect("enqueue single-attempt job");
    let claim = claim_one(pool, &format!("worker-{case}"), job_type).await;
    assert_eq!(claim.id, job_id);
    claim
}

async fn persist_running(pool: &DbPool, claim: &JobQueueRecord, checkpoint: Option<&Value>) {
    mark_job_running(
        pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        claim.worker_id.as_deref().expect("claimed worker"),
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint,
        },
    )
    .await
    .expect("persist running stage");
}

async fn running_timestamps(pool: &DbPool, job_id: Uuid) -> (DateTime<Utc>, DateTime<Utc>) {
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
        .fetch_one(pool)
        .await
        .expect("load heartbeat and execution marker");
    let last_heartbeat_at = last_heartbeat_at.expect("claim should create initial heartbeat");
    let execution_started_persisted_at = execution_started_persisted_at
        .expect("RUNNING progress should mark execution started persisted");
    (last_heartbeat_at, execution_started_persisted_at)
}

async fn assert_terminal_reap(
    pool: &DbPool,
    job_id: Uuid,
    started_without_renewal: bool,
) -> ReapedLeaseRecord {
    expire_lease(pool, job_id).await;
    let result = reap_expired_leases_with_diagnostics(pool, 1, 60_000)
        .await
        .expect("reap expired lease");
    assert_eq!(result.summary.processed, 1);
    assert_eq!(result.summary.terminal_dead_lettered.len(), 1);
    assert_eq!(result.summary.terminal_dead_lettered[0].job_id, job_id);
    let [lease] = result.reaped_leases.try_into().expect("one reaped lease");
    assert_eq!(lease.job_id, job_id);
    assert_eq!(lease.failure.code, "job.lease_expired");
    assert_eq!(
        lease.started_without_renewal_heartbeat,
        started_without_renewal
    );

    let events = list_job_events(pool, None, job_id, 20, None)
        .await
        .expect("list job events");
    for kind in [JobEventType::Failed, JobEventType::DeadLettered] {
        let event = events
            .iter()
            .find(|event| event.event_type == kind)
            .unwrap_or_else(|| panic!("missing {kind:?} event"));
        assert_eq!(
            event.payload.get("started_without_renewal_heartbeat"),
            Some(&json!(started_without_renewal)),
            "{kind:?} heartbeat diagnostics"
        );
    }
    lease
}

#[tokio::test]
async fn reaper_reports_legacy_direct_running_without_renewal_heartbeat() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_direct_running", 4).await;
    let claim =
        claim_single_attempt(&pool, DIRECT_RUNNING_JOB_TYPE, "direct-running-no-renewal").await;
    sleep(Duration::from_millis(5)).await;
    let checkpoint = json!({ "cursor": 900 });
    persist_running(&pool, &claim, Some(&checkpoint)).await;
    assert_eq!(load_job(&pool, claim.id).await.stage, JobStage::Running);

    let (heartbeat, started) = running_timestamps(&pool, claim.id).await;
    assert!(
        heartbeat < started,
        "no renewal heartbeat should exist after RUNNING was persisted"
    );
    clear_execution_started_marker(&pool, &claim).await;

    let lease = assert_terminal_reap(&pool, claim.id, true).await;
    assert_eq!(lease.checkpoint, Some(checkpoint));
    let ReapedLeaseDisposition::DeadLetteredTerminal { payload } = lease.disposition else {
        panic!("terminal reaped lease should include dead-letter payload");
    };
    assert_eq!(payload, json!({ "case": "direct-running-no-renewal" }));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_treats_equal_heartbeat_and_execution_started_as_without_renewal() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_equal_heartbeat", 4).await;
    let claim =
        claim_single_attempt(&pool, EQUAL_HEARTBEAT_JOB_TYPE, "equal-heartbeat-started").await;
    let equal_at = equal_heartbeat_timestamp();
    persist_running_with_equal_heartbeat_and_started_at(&pool, &claim, equal_at).await;
    assert_eq!(
        running_timestamps(&pool, claim.id).await,
        (equal_at, equal_at)
    );
    assert_terminal_reap(&pool, claim.id, true).await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_does_not_treat_progress_after_heartbeat_as_started_without_renewal() {
    let (pool, database) = setup_ephemeral_pool("postgres_reaper_heartbeat_progress", 4).await;
    let claim = claim_single_attempt(
        &pool,
        HEARTBEAT_PROGRESS_JOB_TYPE,
        "heartbeat-then-progress",
    )
    .await;
    let worker_id = claim
        .worker_id
        .as_deref()
        .expect("claimed job should have worker id");

    persist_running(&pool, &claim, None).await;
    clear_execution_started_marker(&pool, &claim).await;
    heartbeat_job(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        worker_id,
        30,
    )
    .await
    .expect("heartbeat running job");

    sleep(Duration::from_millis(5)).await;
    update_job_ordinary_progress(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        worker_id,
        &JobOrdinaryProgressUpdate {
            progress_done: Some(1),
            progress_total: Some(10),
            checkpoint: None,
        },
    )
    .await
    .expect("persist progress after heartbeat");
    assert_terminal_reap(&pool, claim.id, false).await;

    teardown_ephemeral_pool(pool, database).await;
}
