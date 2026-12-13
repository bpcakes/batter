use crate::support;

use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobEventType, JobStage, JobStatus, JobType};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobEnqueue, JobLeaseIdentity, JobOrdinaryProgressUpdate, JobQueueRecord, JobRunningUpdate,
    enqueue_job, list_job_events, mark_job_running, mark_job_running_for_lease,
    update_job_ordinary_progress, update_job_ordinary_progress_for_lease,
};
use runledger_test_support::{
    record_postgres_server_version, setup_ephemeral_pool, teardown_ephemeral_pool,
};
use serde_json::json;
use sqlx::types::Uuid;

use support::{
    claim_one_job, claimed_lease, event_types, load_job, register_test_job_definition, test_job,
};

const JOB_TYPE: &str = "jobs.test.running_progress";

async fn enqueue_and_claim(pool: &DbPool, worker_id: &str) -> JobQueueRecord {
    let payload = json!({"case": "running-progress"});
    let job_id = enqueue_job(
        pool,
        &JobEnqueue {
            stage: Some(JobStage::Queued),
            ..test_job(JobType::new(JOB_TYPE), &payload)
        },
    )
    .await
    .expect("enqueue job");

    let claimed = claim_one_job(pool, worker_id).await;
    assert_eq!(claimed.id, job_id);
    claimed
}

async fn execution_started_persisted_at(
    pool: &DbPool,
    identity: JobLeaseIdentity<'_>,
) -> Option<DateTime<Utc>> {
    sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "SELECT execution_started_persisted_at
         FROM job_attempts
         WHERE job_id = $1
           AND run_number = $2
           AND attempt = $3",
    )
    .bind(identity.job_id)
    .bind(identity.run_number)
    .bind(identity.attempt)
    .fetch_one(pool)
    .await
    .expect("load execution-start marker")
}

async fn fail_stage_changed_insert_for_job(pool: &DbPool, job_id: Uuid) {
    let function_sql = format!(
        "CREATE FUNCTION fail_running_stage_event_for_test()
         RETURNS trigger
         LANGUAGE plpgsql
         AS $$
         BEGIN
             IF NEW.event_type = 'STAGE_CHANGED'::job_event_type
                AND NEW.job_id = '{job_id}'::uuid THEN
                 RAISE EXCEPTION 'injected running stage event failure';
             END IF;
             RETURN NEW;
         END;
         $$"
    );
    sqlx::query(sqlx::AssertSqlSafe(function_sql))
        .execute(pool)
        .await
        .expect("create running-stage failure function");
    sqlx::query(
        "CREATE TRIGGER trg_fail_running_stage_event_for_test
         BEFORE INSERT ON job_events
         FOR EACH ROW
         EXECUTE FUNCTION fail_running_stage_event_for_test()",
    )
    .execute(pool)
    .await
    .expect("create running-stage failure trigger");
}

#[tokio::test]
async fn running_transition_commits_checkpoint_progress_marker_and_audit_together() {
    let (pool, database) = setup_ephemeral_pool("postgres_running_progress_atomic", 4).await;
    record_postgres_server_version(&pool, "running transition atomic progress regression").await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let claimed = enqueue_and_claim(&pool, "worker-running-progress").await;
    let identity = claimed_lease(&claimed);
    let checkpoint = json!({"cursor": 42, "source": "running-transition"});

    mark_job_running_for_lease(
        &pool,
        identity,
        &JobRunningUpdate {
            progress_done: Some(4),
            progress_total: Some(9),
            checkpoint: Some(&checkpoint),
        },
    )
    .await
    .expect("persist running transition with resume state");

    let persisted = load_job(&pool, claimed.id).await;
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.stage, JobStage::Running);
    assert_eq!(persisted.progress_done, Some(4));
    assert_eq!(persisted.progress_total, Some(9));
    assert_eq!(persisted.checkpoint, Some(checkpoint));
    assert!(
        execution_started_persisted_at(&pool, identity)
            .await
            .is_some(),
        "the running transition must persist the execution-start marker"
    );

    let events = list_job_events(&pool, None, claimed.id, 10, None)
        .await
        .expect("list running transition events");
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_type)
            .collect::<Vec<_>>(),
        vec![
            JobEventType::Enqueued,
            JobEventType::Leased,
            JobEventType::StageChanged,
            JobEventType::Progress,
        ]
    );
    assert_eq!(events[2].stage, Some(JobStage::Running));
    assert_eq!(events[3].progress_done, Some(4));
    assert_eq!(events[3].progress_total, Some(9));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn running_transition_rolls_back_as_one_crash_safe_unit_when_audit_fails() {
    let (pool, database) = setup_ephemeral_pool("postgres_running_progress_rollback", 4).await;
    record_postgres_server_version(&pool, "running transition rollback regression").await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let claimed = enqueue_and_claim(&pool, "worker-running-rollback").await;
    let identity = claimed_lease(&claimed);
    let checkpoint = json!({"cursor": "must-not-commit"});
    fail_stage_changed_insert_for_job(&pool, claimed.id).await;

    mark_job_running_for_lease(
        &pool,
        identity,
        &JobRunningUpdate {
            progress_done: Some(1),
            progress_total: Some(2),
            checkpoint: Some(&checkpoint),
        },
    )
    .await
    .expect_err("an audit failure must abort the running transaction");

    let persisted = load_job(&pool, claimed.id).await;
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.stage, JobStage::Queued);
    assert_eq!(persisted.progress_done, None);
    assert_eq!(persisted.progress_total, None);
    assert_eq!(persisted.checkpoint, None);
    assert_eq!(
        execution_started_persisted_at(&pool, identity).await,
        None,
        "the execution marker must roll back with the stage and resume state"
    );
    assert_eq!(
        event_types(&pool, claimed.id).await,
        vec![JobEventType::Enqueued, JobEventType::Leased],
        "no partial running or progress audit record may survive a failed transaction"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn ordinary_progress_is_stage_free_and_does_not_mark_execution_started() {
    let (pool, database) = setup_ephemeral_pool("postgres_ordinary_progress_stage_free", 4).await;
    record_postgres_server_version(&pool, "ordinary stage-free progress regression").await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let claimed = enqueue_and_claim(&pool, "worker-ordinary-progress").await;
    let identity = claimed_lease(&claimed);
    let checkpoint = json!({"cursor": 17});

    update_job_ordinary_progress(
        &pool,
        claimed.id,
        claimed.run_number,
        claimed.attempt,
        identity.worker_id,
        &JobOrdinaryProgressUpdate {
            progress_done: Some(2),
            progress_total: Some(5),
            checkpoint: Some(&checkpoint),
        },
    )
    .await
    .expect("persist ordinary progress");

    let persisted = load_job(&pool, claimed.id).await;
    assert_eq!(persisted.stage, JobStage::Queued);
    assert_eq!(persisted.progress_done, Some(2));
    assert_eq!(persisted.progress_total, Some(5));
    assert_eq!(persisted.checkpoint, Some(checkpoint));
    assert_eq!(execution_started_persisted_at(&pool, identity).await, None);
    assert_eq!(
        event_types(&pool, claimed.id).await,
        vec![
            JobEventType::Enqueued,
            JobEventType::Leased,
            JobEventType::Progress,
        ]
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn ordinary_progress_preserves_running_stage_and_execution_marker() {
    let (pool, database) = setup_ephemeral_pool("postgres_running_stage_preserved", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;
    let claimed = enqueue_and_claim(&pool, "worker-stage-preserved").await;
    let identity = claimed_lease(&claimed);
    mark_job_running(
        &pool,
        claimed.id,
        claimed.run_number,
        claimed.attempt,
        identity.worker_id,
        &JobRunningUpdate {
            progress_done: Some(1),
            progress_total: Some(3),
            checkpoint: None,
        },
    )
    .await
    .expect("start execution");
    let started = execution_started_persisted_at(&pool, identity).await;
    assert!(started.is_some());
    let checkpoint = json!({"cursor": 2});
    update_job_ordinary_progress_for_lease(
        &pool,
        identity,
        &JobOrdinaryProgressUpdate {
            progress_done: Some(2),
            progress_total: Some(3),
            checkpoint: Some(&checkpoint),
        },
    )
    .await
    .expect("ordinary update after start");
    let persisted = load_job(&pool, claimed.id).await;
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.stage, JobStage::Running);
    assert_eq!(persisted.progress_done, Some(2));
    assert_eq!(persisted.progress_total, Some(3));
    assert_eq!(persisted.checkpoint, Some(checkpoint));
    assert_eq!(
        execution_started_persisted_at(&pool, identity).await,
        started
    );
    assert_eq!(
        event_types(&pool, claimed.id).await,
        vec![
            JobEventType::Enqueued,
            JobEventType::Leased,
            JobEventType::StageChanged,
            JobEventType::Progress,
            JobEventType::Progress,
        ]
    );
    teardown_ephemeral_pool(pool, database).await;
}
