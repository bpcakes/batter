use std::time::Duration;

use runledger_core::jobs::{
    JobRetryTiming, JobStatus, JobType, StepKey, WorkflowRunEnqueueBuilder, WorkflowStepEnqueue,
    WorkflowStepEnqueueBuilder, WorkflowStepStatus, WorkflowType,
};
use runledger_postgres::DbTx;
use runledger_postgres::jobs::test_support::workflow_run_release_lock_key;
use runledger_postgres::jobs::{
    JobContinuationUpdate, JobFailureRetry, JobFailureUpdate, JobFailureUpdateKind,
    JobLeaseIdentity, JobQueueRecord, WorkflowRunDbRecord, WorkflowRunMutationScope,
    WorkflowStepDbRecord, cancel_workflow_run_tx, claim_jobs_for_types,
    complete_external_workflow_step_tx, complete_job_continuation_with_outcome,
    complete_job_failure_with_outcome_for_lease, complete_job_success, enqueue_workflow_run,
    get_job_by_id, list_workflow_steps,
};
use serde_json::json;
use sqlx::types::Uuid;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::support::{external_step, gate_success, query_error_code, register_job_definition};
use runledger_test_support::{
    EphemeralDatabase, setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool,
    teardown_ephemeral_pool,
};

use crate::transactions::{hold_release_lock, repeatable_read};
use crate::workflow_locks::{
    self, await_spawned_task, setup_case, spawn_cancel, wait_for_lock_activity,
};

async fn hold_job(pool: &sqlx::PgPool, job_id: Uuid) -> DbTx<'static> {
    let mut tx = pool.begin().await.expect("begin held job tx");
    sqlx::query!("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE", job_id)
        .fetch_one(&mut *tx)
        .await
        .expect("lock job row");
    tx
}

async fn lock_step(tx: &mut DbTx<'_>, step_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "SELECT id FROM workflow_steps WHERE id = $1 FOR UPDATE",
        step_id
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(())
}

async fn hold_step(pool: &sqlx::PgPool, step_id: Uuid) -> DbTx<'static> {
    let mut tx = pool.begin().await.expect("begin held step tx");
    lock_step(&mut tx, step_id)
        .await
        .expect("hold workflow step row");
    tx
}

async fn assert_step_unlocked(pool: &sqlx::PgPool, step_id: Uuid, message: &str) {
    let mut tx = pool.begin().await.expect("begin probe tx");
    sqlx::query!("SELECT set_config('lock_timeout', '100ms', true) AS \"lock_timeout!\"")
        .fetch_one(&mut *tx)
        .await
        .expect("set probe lock timeout");
    lock_step(&mut tx, step_id).await.expect(message);
    tx.rollback().await.expect("rollback probe tx");
}

impl workflow_locks::WorkflowCase {
    fn root(&self) -> WorkflowStepEnqueue<'_> {
        self.job("root").try_build().expect("build root job step")
    }

    fn terminal_dependent(&self) -> WorkflowStepEnqueue<'_> {
        self.job("dependent")
            .depends_on_terminal(&[StepKey::new("gate")])
            .try_build()
            .expect("build terminal dependent job step")
    }

    async fn enqueue_through_gate(&self, pool: &sqlx::PgPool) -> WorkflowRunDbRecord {
        let run = self
            .enqueue(
                pool,
                [
                    self.gate(),
                    self.job_after("parent", "gate"),
                    self.job_after("child", "parent"),
                ],
            )
            .await;
        let mut tx = pool.begin().await.expect("begin external completion tx");
        complete_external_workflow_step_tx(&mut tx, &gate_success(run.id))
            .await
            .expect("complete external gate");
        tx.commit().await.expect("commit external gate");
        run
    }

    async fn claim(&self, pool: &sqlx::PgPool, worker: &str) -> JobQueueRecord {
        claim_jobs_for_types(pool, worker, 30, 1, &[self.job_type()])
            .await
            .expect("claim workflow job")
            .pop()
            .unwrap_or_else(|| panic!("expected a claimable job for {worker}"))
    }
}

async fn setup_claimed_continuation_workflow(
    database_name: &str,
) -> (
    sqlx::PgPool,
    EphemeralDatabase,
    WorkflowRunDbRecord,
    WorkflowStepDbRecord,
    JobQueueRecord,
) {
    let (pool, database) = setup_ephemeral_pool(database_name, 8).await;
    let job_type = JobType::new("jobs.test.workflow_continuation_cancel_race");
    register_job_definition(&pool, job_type).await;
    let payload = json!({"test": "workflow_continuation_cancel_race"});
    let metadata = json!({});
    let step = WorkflowStepEnqueueBuilder::new(StepKey::new("root"), job_type, &payload)
        .allow_handler_continuation()
        .try_build()
        .expect("build continuation-enabled workflow step");
    let workflow = WorkflowRunEnqueueBuilder::new(
        WorkflowType::new("workflow.test.continuation_cancel_race"),
        &metadata,
    )
    .step(step)
    .try_build()
    .expect("build continuation cancellation workflow");
    let run = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("enqueue continuation cancellation workflow");
    let step = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list continuation cancellation steps")
        .into_iter()
        .next()
        .expect("continuation cancellation step exists");
    let mut jobs =
        claim_jobs_for_types(&pool, "worker-continuation-cancel-race", 30, 1, &[job_type])
            .await
            .expect("claim continuation cancellation job");
    let job = jobs.pop().expect("continuation job should be claimable");

    (pool, database, run, step, job)
}

#[tokio::test]
async fn cancel_workflow_run_rejects_non_read_committed_transaction() {
    let (pool, database, case) = setup_case("cancel_isolation", 8).await;
    let run = case.enqueue(&pool, [case.root()]).await;

    let mut tx = repeatable_read(&pool).await;
    let error = cancel_workflow_run_tx(
        &mut tx,
        run.id,
        WorkflowRunMutationScope::Global,
        Some("test.cancel"),
        None,
        None,
    )
    .await
    .expect_err("cancel should reject non-read-committed isolation");
    assert_eq!(
        query_error_code(&error),
        Some("workflow.cancel_unsupported_isolation")
    );
    tx.rollback().await.expect("rollback repeatable read tx");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_job_completion_rejects_non_read_committed_transaction() {
    let (pool, database, case) = setup_case("terminal_isolation", 1).await;
    case.enqueue(&pool, [case.root()]).await;

    let job = case.claim(&pool, "worker-terminal-isolation").await;
    let worker_id = job.worker_id.clone().expect("claimed job has worker id");

    sqlx::query("SET default_transaction_isolation = 'repeatable read'")
        .execute(&pool)
        .await
        .expect("set default isolation to repeatable read");
    let error = complete_job_success(&pool, job.id, job.run_number, job.attempt, &worker_id, None)
        .await
        .expect_err("workflow terminal completion should reject non-read-committed isolation");
    assert_eq!(
        query_error_code(&error),
        Some("workflow.terminal_completion_unsupported_isolation")
    );
    sqlx::query("SET default_transaction_isolation = 'read committed'")
        .execute(&pool)
        .await
        .expect("reset default isolation to read committed");

    let persisted = get_job_by_id(&pool, None, job.id)
        .await
        .expect("load workflow job")
        .expect("workflow job exists");
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.worker_id.as_deref(), Some(worker_id.as_str()));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_workflow_completion_rejects_non_read_committed_transaction() {
    let (pool, database) = setup_ephemeral_pool("workflow_external_completion_isolation", 8).await;

    let payload = json!({"test": "workflow_external_completion_isolation"});
    let metadata = json!({});
    let gate = external_step("gate", &payload);
    let workflow = WorkflowRunEnqueueBuilder::new(
        WorkflowType::new("workflow.test.external_completion_isolation"),
        &metadata,
    )
    .step(gate)
    .try_build()
    .expect("build workflow");
    let run = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("enqueue workflow run");

    let mut tx = repeatable_read(&pool).await;
    let error = complete_external_workflow_step_tx(&mut tx, &gate_success(run.id))
        .await
        .expect_err("external completion should reject non-read-committed isolation");
    assert_eq!(
        query_error_code(&error),
        Some("workflow.external_completion_unsupported_isolation")
    );
    tx.rollback().await.expect("rollback repeatable read tx");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn cancel_workflow_run_locks_job_rows_before_workflow_steps() {
    let (pool, database, case) = setup_case("cancel_lock_order", 8).await;
    let run = case.enqueue(&pool, [case.root()]).await;
    let step = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .next()
        .expect("workflow step exists");
    let job_id = step.job_id.expect("root job step should be enqueued");

    let held_job_tx = hold_job(&pool, job_id).await;

    let mut cancel_task = spawn_cancel(&pool, run.id);

    wait_for_lock_activity(&pool, "lock_workflow_step_jobs_for_update", 100).await;

    assert_step_unlocked(
        &pool,
        step.id,
        "cancel must not hold workflow step locks while waiting on job rows",
    )
    .await;

    held_job_tx.rollback().await.expect("release held job lock");
    await_spawned_task(
        &mut cancel_task,
        "cancel task should finish after job lock release",
    )
    .await
    .expect("cancel workflow run should succeed");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn handler_continuation_wins_job_lock_before_workflow_cancellation() {
    let (pool, database, run, step, job) =
        setup_claimed_continuation_workflow("workflow_continuation_then_cancel").await;
    let worker_id = job.worker_id.clone().expect("claimed job has worker id");
    let held_step_tx = hold_step(&pool, step.id).await;

    let continuation_pool = pool.clone();
    let mut continuation_task = tokio::spawn(async move {
        let checkpoint = json!({"cursor": 1});
        complete_job_continuation_with_outcome(
            &continuation_pool,
            job.id,
            job.run_number,
            job.attempt,
            &worker_id,
            &JobContinuationUpdate {
                delay: Duration::ZERO,
                progress_done: Some(1),
                progress_total: Some(2),
                checkpoint: Some(&checkpoint),
            },
        )
        .await
    });
    wait_for_lock_activity(&pool, "lock_workflow_step_for_handler_continuation", 100).await;

    let mut cancel_task = spawn_cancel(&pool, run.id);
    wait_for_lock_activity(&pool, "lock_workflow_step_jobs_for_update", 100).await;

    held_step_tx
        .rollback()
        .await
        .expect("release held workflow step");
    await_spawned_task(
        &mut continuation_task,
        "continuation should finish after workflow step lock release",
    )
    .await
    .expect("continuation should commit before cancellation");
    await_spawned_task(
        &mut cancel_task,
        "cancellation should finish after continuation releases the job row",
    )
    .await
    .expect("cancellation should succeed after continuation");

    let canceled_job = get_job_by_id(&pool, None, step.job_id.expect("step has job id"))
        .await
        .expect("load canceled continued job")
        .expect("continued job exists");
    assert_eq!(canceled_job.status, JobStatus::Canceled);
    assert_eq!(canceled_job.run_number, 2);
    let canceled_steps = list_workflow_steps(&pool, None, step.workflow_run_id)
        .await
        .expect("list canceled steps");
    assert_eq!(canceled_steps[0].status, WorkflowStepStatus::Canceled);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_cancellation_wins_job_lock_before_handler_continuation() {
    let (pool, database, run, step, job) =
        setup_claimed_continuation_workflow("workflow_cancel_then_continuation").await;
    let worker_id = job.worker_id.clone().expect("claimed job has worker id");
    let held_step_tx = hold_step(&pool, step.id).await;

    let mut cancel_task = spawn_cancel(&pool, run.id);
    let cancel_pid = wait_for_lock_activity(&pool, "lock_workflow_steps_for_update", 100).await;

    let continuation_pool = pool.clone();
    let mut continuation_task = tokio::spawn(async move {
        complete_job_continuation_with_outcome(
            &continuation_pool,
            job.id,
            job.run_number,
            job.attempt,
            &worker_id,
            &JobContinuationUpdate {
                delay: Duration::ZERO,
                progress_done: None,
                progress_total: None,
                checkpoint: None,
            },
        )
        .await
    });
    workflow_locks::wait_for_blocked_backend(&pool, "FROM job_queue", Some(cancel_pid), 90).await;

    held_step_tx
        .rollback()
        .await
        .expect("release held workflow step");
    await_spawned_task(
        &mut cancel_task,
        "cancellation should finish after workflow step lock release",
    )
    .await
    .expect("cancellation should commit");
    let continuation_error = await_spawned_task(
        &mut continuation_task,
        "continuation should return after cancellation releases the job row",
    )
    .await
    .expect_err("canceled lease cannot continue");
    assert_eq!(
        query_error_code(&continuation_error),
        Some("job.lease_owner_mismatch")
    );

    let canceled_job = get_job_by_id(&pool, None, step.job_id.expect("step has job id"))
        .await
        .expect("load canceled job")
        .expect("job exists");
    assert_eq!(canceled_job.status, JobStatus::Canceled);
    assert_eq!(canceled_job.run_number, 1);
    let canceled_steps = list_workflow_steps(&pool, None, step.workflow_run_id)
        .await
        .expect("list canceled steps");
    assert_eq!(canceled_steps[0].status, WorkflowStepStatus::Canceled);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn cancel_workflow_run_relocks_jobs_that_appear_while_waiting_for_release_lock() {
    let (pool, database, case) = setup_case("cancel_late_job_lock", 8).await;
    let run = case
        .enqueue(&pool, [case.gate(), case.terminal_dependent()])
        .await;
    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    let gate_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "gate")
        .expect("gate step exists")
        .clone();
    let dependent_step = steps
        .into_iter()
        .find(|step| step.step_key.as_str() == "dependent")
        .expect("dependent step exists");
    assert_eq!(gate_step.status, WorkflowStepStatus::WaitingForExternal);
    assert_eq!(dependent_step.status, WorkflowStepStatus::Blocked);
    assert!(dependent_step.job_id.is_none());

    let advisory_tx = hold_release_lock(&pool, run.id).await;

    let mut cancel_task = spawn_cancel(&pool, run.id);

    wait_for_lock_activity(&pool, "lock_workflow_run_release", 100).await;

    let late_job_id = release_blocked_job_step_for_test(&pool, &gate_step, &dependent_step).await;
    let held_job_tx = hold_job(&pool, late_job_id).await;

    advisory_tx
        .rollback()
        .await
        .expect("release workflow release advisory lock");
    wait_for_lock_activity(&pool, "lock_workflow_step_jobs_for_update", 100).await;

    assert_step_unlocked(
        &pool,
        dependent_step.id,
        "cancel must relock the late job before holding workflow step locks",
    )
    .await;

    held_job_tx.rollback().await.expect("release held job lock");
    await_spawned_task(
        &mut cancel_task,
        "cancel task should finish after job lock release",
    )
    .await
    .expect("cancel workflow run should succeed");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn retryable_workflow_job_failure_returns_step_to_enqueued() {
    let (pool, database, case) = setup_case("retryable_step_enqueued", 8).await;
    let run = case.enqueue(&pool, [case.root()]).await;

    let job = case.claim(&pool, "worker-retryable").await;

    let running_step = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .next()
        .expect("workflow step exists");
    assert_eq!(running_step.status, WorkflowStepStatus::Running);

    complete_job_failure_with_outcome_for_lease(
        &pool,
        JobLeaseIdentity::new(
            job.id,
            job.run_number,
            job.attempt,
            job.worker_id.as_deref().expect("claimed job has worker id"),
        ),
        &JobFailureUpdate {
            kind: JobFailureUpdateKind::Retryable(
                JobFailureRetry::new(1, Some(JobRetryTiming::After(Duration::from_millis(1))))
                    .expect("valid policy delay"),
            ),
            code: "test.retryable",
            message: "retryable failure",
        },
    )
    .await
    .expect("complete job with retryable failure");

    let persisted_job = get_job_by_id(&pool, None, job.id)
        .await
        .expect("load job")
        .expect("job exists");
    assert_eq!(persisted_job.status, JobStatus::Pending);

    let retried_step = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .next()
        .expect("workflow step exists");
    assert_eq!(retried_step.status, WorkflowStepStatus::Enqueued);
    assert_eq!(retried_step.job_id, Some(job.id));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn cancel_workflow_run_does_not_release_blocked_on_terminal_dependents() {
    let (pool, database, case) = setup_case("cancel_no_release", 8).await;
    let run = case
        .enqueue(&pool, [case.gate(), case.terminal_dependent()])
        .await;

    let mut tx = pool.begin().await.expect("begin cancel tx");
    cancel_workflow_run_tx(
        &mut tx,
        run.id,
        WorkflowRunMutationScope::Global,
        Some("test.cancel"),
        None,
        None,
    )
    .await
    .expect("cancel workflow run");
    tx.commit().await.expect("commit cancel tx");

    let job_count = sqlx::query_scalar!(
        "SELECT count(*) AS \"count!\"
         FROM job_queue jq
         JOIN workflow_steps ws ON ws.job_id = jq.id
         WHERE ws.workflow_run_id = $1",
        run.id,
    )
    .fetch_one(&pool)
    .await
    .expect("count workflow jobs");
    assert_eq!(job_count, 0);

    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    assert_eq!(steps.len(), 2);
    assert!(
        steps
            .iter()
            .all(|step| step.status == WorkflowStepStatus::Canceled)
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn release_blocked_job_step_for_test(
    pool: &sqlx::PgPool,
    prerequisite: &WorkflowStepDbRecord,
    step: &WorkflowStepDbRecord,
) -> Uuid {
    let job_type = step
        .job_type
        .as_ref()
        .expect("job-backed step should have job_type")
        .as_str();
    let priority = step.priority.expect("job-backed step should have priority");
    let max_attempts = step
        .max_attempts
        .expect("job-backed step should have max_attempts");
    let timeout_seconds = step
        .timeout_seconds
        .expect("job-backed step should have timeout_seconds");
    let stage = step.stage.expect("job-backed step should have stage");

    let mut tx = pool.begin().await.expect("begin late job release tx");
    let prerequisite_updated = sqlx::query!(
        "UPDATE workflow_steps
         SET status = 'CANCELED',
             finished_at = COALESCE(finished_at, now()),
             updated_at = now()
         WHERE id = $1
           AND status = 'WAITING_FOR_EXTERNAL'",
        prerequisite.id,
    )
    .execute(&mut *tx)
    .await
    .expect("mark prerequisite terminal for late release")
    .rows_affected();
    assert_eq!(prerequisite_updated, 1);

    let row = sqlx::query!(
        "INSERT INTO job_queue (
            job_type,
            organization_id,
            payload,
            priority,
            max_attempts,
            timeout_seconds,
            next_run_at,
            stage
         )
         VALUES ($1, $2, $3::jsonb, $4, $5, $6, now(), $7)
         RETURNING id",
        job_type,
        step.organization_id,
        &step.payload,
        priority,
        max_attempts,
        timeout_seconds,
        stage.as_db_value(),
    )
    .fetch_one(&mut *tx)
    .await
    .expect("insert late workflow job");

    let updated = sqlx::query!(
        "UPDATE workflow_steps
         SET status = 'ENQUEUED',
             job_id = $2,
             released_at = COALESCE(released_at, now()),
             dependency_count_pending = 0,
             dependency_count_unsatisfied = 0,
             status_reason = NULL,
             last_error_code = NULL,
             last_error_message = NULL,
             updated_at = now()
         WHERE id = $1
           AND status = 'BLOCKED'
           AND job_id IS NULL",
        step.id,
        row.id,
    )
    .execute(&mut *tx)
    .await
    .expect("mark late workflow job step enqueued")
    .rows_affected();
    assert_eq!(updated, 1);

    tx.commit().await.expect("commit late job release tx");
    row.id
}

#[path = "workflow_cancel_lock_order/release.rs"]
mod release;
