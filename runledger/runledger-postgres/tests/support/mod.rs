#![allow(
    dead_code,
    reason = "each integration-test crate uses a different subset of this shared support module"
)]

use runledger_core::jobs::{
    JobEventType, JobType, WorkflowRunEnqueueBuilder, WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobDefinitionUpsert, JobEnqueue, JobLeaseIdentity, JobQueueRecord, WorkflowStepDbRecord,
    claim_jobs, enqueue_job, enqueue_workflow_run, get_job_by_id, list_job_events,
    list_workflow_steps, upsert_job_definition_tx,
};
use serde_json::Value;
use sqlx::types::Uuid;

pub async fn profiled_database(pool: &DbPool) -> runledger_postgres::RunledgerDatabase {
    use runledger_postgres::{PgSessionProfile, PgSessionTimeouts};
    let options = pool.connect_options();
    let login = options.get_username();
    let profile = PgSessionProfile::new(
        login,
        login,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid test profile");
    runledger_postgres::low_level::connect_database((*options).clone(), profile, 1)
        .await
        .expect("profiled test database")
}

pub async fn migrate_profiled(
    pool: &DbPool,
) -> Result<(), runledger_postgres::SchemaCompatibilityError> {
    let database = profiled_database(pool).await;
    let result = runledger_postgres::migrate_after_idempotency_cutover(&database).await;
    database.pool().close().await;
    result
}

pub async fn verify_profiled(
    pool: &DbPool,
) -> Result<
    runledger_postgres::SchemaCompatibilitySnapshot,
    runledger_postgres::SchemaCompatibilityError,
> {
    let database = profiled_database(pool).await;
    let result =
        runledger_postgres::ensure_schema_compatible_after_idempotency_cutover(&database).await;
    database.pool().close().await;
    result
}

pub fn test_job_definition(job_type: &str) -> JobDefinitionUpsert<'_> {
    JobDefinitionUpsert {
        job_type: JobType::new(job_type),
        version: 1,
        max_attempts: 3,
        default_timeout_seconds: 60,
        default_priority: 100,
        is_enabled: true,
    }
}

pub async fn register_definition(pool: &DbPool, definition: &JobDefinitionUpsert<'_>) {
    let mut tx = pool.begin().await.expect("begin definition transaction");
    upsert_job_definition_tx(&mut tx, definition)
        .await
        .expect("upsert definition");
    tx.commit().await.expect("commit definition");
}

pub async fn register_test_job_definition(pool: &DbPool, job_type: &str) {
    register_definition(pool, &test_job_definition(job_type)).await;
}

pub fn test_job<'a>(job_type: JobType<'a>, payload: &'a Value) -> JobEnqueue<'a> {
    JobEnqueue {
        job_type,
        organization_id: None,
        payload,
        priority: None,
        max_attempts: None,
        timeout_seconds: None,
        next_run_at: None,
        idempotency_key: None,
        stage: None,
    }
}

pub fn keyed_test_job<'a>(
    job_type: JobType<'a>,
    payload: &'a Value,
    idempotency_key: &'a str,
) -> JobEnqueue<'a> {
    JobEnqueue {
        idempotency_key: Some(idempotency_key),
        ..test_job(job_type, payload)
    }
}

pub async fn enqueue_test_job(
    pool: &DbPool,
    job_type: &str,
    organization_id: Option<Uuid>,
    payload: &Value,
) -> Uuid {
    enqueue_job(
        pool,
        &JobEnqueue {
            organization_id,
            ..test_job(JobType::new(job_type), payload)
        },
    )
    .await
    .expect("enqueue test job")
}

pub async fn enqueue_single_step_workflow(
    pool: &DbPool,
    workflow_type: &str,
    metadata: &Value,
    step: WorkflowStepEnqueueBuilder<'_>,
) -> (WorkflowStepDbRecord, Uuid) {
    let step = step.try_build().expect("build workflow step");
    let key = step.step_key();
    let continuation = step.allows_handler_continuation();
    let workflow = WorkflowRunEnqueueBuilder::new(WorkflowType::new(workflow_type), metadata)
        .step(step)
        .try_build()
        .expect("build workflow");
    let run = enqueue_workflow_run(pool, &workflow)
        .await
        .expect("enqueue workflow");
    let [stored] = list_workflow_steps(pool, None, run.id)
        .await
        .expect("list workflow steps")
        .try_into()
        .expect("one workflow step");
    assert_eq!(stored.workflow_run_id, run.id);
    assert_eq!(stored.step_key.as_str(), key.as_str());
    assert_eq!(stored.allow_handler_continuation, continuation);
    let job_id = stored.job_id.expect("workflow step job should be released");
    (stored, job_id)
}

pub async fn claim_one_job(pool: &DbPool, worker_id: &str) -> JobQueueRecord {
    claim_jobs(pool, worker_id, 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("one job should be claimable")
}

pub fn claimed_lease(job: &JobQueueRecord) -> JobLeaseIdentity<'_> {
    JobLeaseIdentity::new(
        job.id,
        job.run_number,
        job.attempt,
        job.worker_id.as_deref().expect("claimed job has worker id"),
    )
}

pub async fn expire_lease(pool: &DbPool, job_id: Uuid) {
    let result = sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = now() - interval '10 seconds'
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .expect("expire lease");
    assert_eq!(result.rows_affected(), 1);
}

pub async fn load_job(pool: &DbPool, job_id: Uuid) -> JobQueueRecord {
    get_job_by_id(pool, None, job_id)
        .await
        .expect("load job")
        .expect("job exists")
}

pub async fn assert_job_unchanged(pool: &DbPool, job_id: Uuid, before: &JobQueueRecord) {
    let after = load_job(pool, job_id).await;
    assert_eq!(after.id, before.id);
    assert_eq!(after.status, before.status);
    assert_eq!(after.run_number, before.run_number);
    assert_eq!(after.stage, before.stage);
    assert_eq!(after.attempt, before.attempt);
    assert_eq!(after.next_run_at, before.next_run_at);
    assert_eq!(after.worker_id, before.worker_id);
    assert_eq!(after.lease_expires_at, before.lease_expires_at);
    assert_eq!(after.last_heartbeat_at, before.last_heartbeat_at);
    assert_eq!(after.started_at, before.started_at);
    assert_eq!(after.finished_at, before.finished_at);
    assert_progress_unchanged(before, &after);
    assert_eq!(after.status_reason, before.status_reason);
    assert_eq!(after.last_error_code, before.last_error_code);
    assert_eq!(after.last_error_message, before.last_error_message);
    assert_eq!(after.updated_at, before.updated_at);
}

fn assert_progress_unchanged(before: &JobQueueRecord, after: &JobQueueRecord) {
    assert_eq!(after.progress_done, before.progress_done);
    assert_eq!(after.progress_total, before.progress_total);
    assert_eq!(after.progress_pct, before.progress_pct);
    assert_eq!(after.checkpoint, before.checkpoint);
    assert_eq!(after.output, before.output);
}

pub async fn event_types(pool: &DbPool, job_id: Uuid) -> Vec<JobEventType> {
    list_job_events(pool, None, job_id, 10, None)
        .await
        .expect("list job events")
        .into_iter()
        .map(|event| event.event_type)
        .collect()
}

pub async fn assert_event_types(pool: &DbPool, job_id: Uuid, expected: &[JobEventType]) {
    assert_eq!(event_types(pool, job_id).await, expected);
}
