mod support;

use std::time::Duration;

use runledger_core::jobs::{
    JobType, StepKey, WorkflowRunEnqueueBuilder, WorkflowRunStatus, WorkflowStepEnqueue,
    WorkflowStepEnqueueBuilder, WorkflowStepStatus, WorkflowType,
};
use runledger_postgres::jobs::{
    CompleteExternalWorkflowStepInput, DEFAULT_WORKFLOW_RUN_WAIT_TIMEOUT,
    ExternalWorkflowStepTerminalOutcome, JobCompletionUpdate, JobFailureUpdate,
    JobFailureUpdateKind, JobLeaseIdentity, JobQueueRecord, WorkflowRunHandle,
    WorkflowRunHandleError, WorkflowRunHandleScope, WorkflowRunReadScope, WorkflowRunWaitOptions,
    cancel_workflow_run_tx, claim_jobs_for_types, complete_external_workflow_step,
    complete_job_failure_with_outcome_for_lease, complete_job_success, enqueue_workflow_run_handle,
    list_workflow_steps, retrieve_workflow_run_handle, workflow_run_handle,
};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Uuid;
use tokio::time::sleep;

use support::register_test_job_definition;

const RESULT_JOB_TYPE: &str = "jobs.test.workflow_result";

async fn enqueue_job_workflow(pool: &PgPool, result_key: Option<&str>) -> WorkflowRunHandle {
    register_test_job_definition(pool, RESULT_JOB_TYPE).await;
    let payload = json!({"work": "result"});
    let step = WorkflowStepEnqueueBuilder::new(
        StepKey::new(result_key.unwrap_or("only")),
        JobType::new(RESULT_JOB_TYPE),
        &payload,
    )
    .try_build()
    .expect("build job step");
    enqueue_workflow(pool, step, result_key).await
}

async fn enqueue_external_workflow(pool: &PgPool, result_key: Option<&str>) -> WorkflowRunHandle {
    let payload = json!({"gate": "approval"});
    let step = WorkflowStepEnqueueBuilder::new_external(StepKey::new("approval"), &payload)
        .try_build()
        .expect("build external gate");
    enqueue_workflow(pool, step, result_key).await
}

async fn enqueue_workflow(
    pool: &PgPool,
    step: WorkflowStepEnqueue<'_>,
    result_key: Option<&str>,
) -> WorkflowRunHandle {
    let metadata = json!({"test": "workflow_result"});
    let mut builder =
        WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test.result"), &metadata);
    if let Some(key) = result_key {
        builder = builder.try_result_step_key(key).expect("set result step");
    }
    let workflow = builder.step(step).try_build().expect("build workflow");
    enqueue_workflow_run_handle(pool, &workflow)
        .await
        .expect("enqueue workflow handle")
}

async fn claim_result_job(pool: &PgPool, worker: &str) -> JobQueueRecord {
    claim_jobs_for_types(pool, worker, 30, 1, &[JobType::new(RESULT_JOB_TYPE)])
        .await
        .expect("claim result job")
        .pop()
        .expect("result job should be claimable")
}

async fn complete_result_job(
    pool: &PgPool,
    job: &JobQueueRecord,
    output: &Value,
    progress: Option<i64>,
) {
    complete_job_success(
        pool,
        job.id,
        job.run_number,
        job.attempt,
        job.worker_id.as_deref().expect("claimed worker"),
        Some(&JobCompletionUpdate {
            progress_done: progress,
            progress_total: progress,
            checkpoint: None,
            output: Some(output),
        }),
    )
    .await
    .expect("complete result job");
}

#[test]
fn workflow_wait_options_default_is_bounded() {
    let options = WorkflowRunWaitOptions::default();

    assert_eq!(options.timeout, Some(Duration::from_secs(300)));
    assert_eq!(options.timeout, Some(DEFAULT_WORKFLOW_RUN_WAIT_TIMEOUT));
    assert_eq!(options.poll_interval, Duration::from_secs(1));
}

#[tokio::test]
async fn workflow_handle_waits_for_declared_job_result() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_job_result", 8).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-result").await;
    let expected_output = json!({"artifact_id": "artifact_123"});
    let output_for_task = expected_output.clone();
    let completion_pool = pool.clone();

    let completion = tokio::spawn(async move {
        sleep(Duration::from_millis(100)).await;
        complete_result_job(&completion_pool, &job, &output_for_task, Some(1)).await;
    });

    let result = handle
        .get_result(WorkflowRunWaitOptions {
            timeout: Some(Duration::from_secs(2)),
            poll_interval: Duration::from_secs(5),
        })
        .await
        .expect("workflow result should be available");
    completion.await.expect("completion task should join");

    assert_eq!(result.workflow_run_id, handle.workflow_run_id);
    assert_eq!(result.result_step_key.as_str(), "result");
    assert_eq!(result.result, expected_output);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_zero_timeout_reads_committed_result() {
    assert_committed_result(
        "workflow_handle_zero_timeout_ready",
        Duration::ZERO,
        Duration::from_secs(30),
    )
    .await;
}

#[tokio::test]
async fn workflow_handle_oversized_timeout_reads_committed_result() {
    assert_committed_result(
        "workflow_handle_oversized_timeout_ready",
        Duration::MAX,
        Duration::MAX,
    )
    .await;
}

async fn assert_committed_result(name: &str, timeout: Duration, poll_interval: Duration) {
    let (pool, database) = setup_ephemeral_pool(name, 8).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;
    let job = claim_result_job(&pool, "worker-committed").await;
    let output = json!({"artifact_id": name});
    complete_result_job(&pool, &job, &output, Some(1)).await;

    let result = handle
        .get_result(WorkflowRunWaitOptions {
            timeout: Some(timeout),
            poll_interval,
        })
        .await
        .expect("read committed result");
    assert_eq!(result.result, output);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_reports_missing_result_declaration() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_no_result", 8).await;
    let handle = enqueue_job_workflow(&pool, None).await;

    let job = claim_result_job(&pool, "worker-no-result").await;
    let output = json!({"ignored": true});
    complete_result_job(&pool, &job, &output, None).await;

    let error = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect_err("workflow without result declaration should fail");
    assert!(matches!(error, WorkflowRunHandleError::ResultNotDeclared));
    assert_eq!(error.code(), "workflow.result_not_declared");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_reports_missing_result_declaration_before_terminal() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_no_result_running", 8).await;
    let handle = enqueue_job_workflow(&pool, None).await;

    let error = tokio::time::timeout(
        Duration::from_millis(200),
        handle.get_result(WorkflowRunWaitOptions {
            timeout: Some(Duration::from_secs(30)),
            poll_interval: Duration::from_secs(30),
        }),
    )
    .await
    .expect("missing declaration should not wait")
    .expect_err("workflow without result declaration should fail before terminal");
    assert!(matches!(error, WorkflowRunHandleError::ResultNotDeclared));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_timeout_does_not_self_starve_single_connection_pool() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_timeout_single_conn", 1).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        handle.get_result(WorkflowRunWaitOptions {
            timeout: Some(Duration::from_millis(100)),
            poll_interval: Duration::from_secs(30),
        }),
    )
    .await
    .expect("single-connection waits should not stall on listener self-starvation")
    .expect_err("pending declared result should time out");
    assert!(matches!(error, WorkflowRunHandleError::Timeout));
    assert_eq!(error.code(), "workflow.result_wait_timeout");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_oversized_poll_interval_times_out_without_panic() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_oversized_poll_interval", 1).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        handle.get_result(WorkflowRunWaitOptions {
            timeout: Some(Duration::from_millis(100)),
            poll_interval: Duration::MAX,
        }),
    )
    .await
    .expect("oversized poll interval should not panic or stall beyond timeout")
    .expect_err("pending declared result should time out");
    assert!(matches!(error, WorkflowRunHandleError::Timeout));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_deadline_poll_observes_result_without_listener() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_deadline_poll", 1).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-deadline-poll").await;
    let expected_output = json!({"artifact_id": "artifact_deadline_poll"});
    let output_for_task = expected_output.clone();
    let completion_pool = pool.clone();
    let completion = tokio::spawn(async move {
        sleep(Duration::from_millis(100)).await;
        complete_result_job(&completion_pool, &job, &output_for_task, Some(1)).await;
    });

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        handle.get_result(WorkflowRunWaitOptions {
            timeout: Some(Duration::from_millis(500)),
            poll_interval: Duration::from_secs(30),
        }),
    )
    .await
    .expect("deadline poll wait should not stall")
    .expect("deadline poll should observe completed result");
    completion.await.expect("completion task should join");

    assert_eq!(result.result, expected_output);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_pre_deadline_poll_timeout_runs_final_probe() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_final_probe_after_poll", 1).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-final-probe-poll").await;
    let expected_output = json!({"artifact_id": "artifact_final_probe_after_poll"});
    let block_poll = async {
        sleep(Duration::from_millis(150)).await;
        complete_result_job(&pool, &job, &expected_output, Some(1)).await;
        pool.acquire().await.expect("hold connection before poll")
    };

    let output = final_probe_output(&handle, Duration::from_secs(2), block_poll).await;
    assert_eq!(output, expected_output);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_initial_lookup_timeout_runs_final_probe() {
    let (pool, database) =
        setup_ephemeral_pool("workflow_handle_final_probe_initial_lookup", 1).await;
    let side_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect side pool");
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-final-probe-initial").await;
    let expected_output = json!({"artifact_id": "artifact_final_probe_initial_lookup"});
    let held = pool.acquire().await.expect("block initial lookup");
    let block_lookup = async {
        complete_result_job(&side_pool, &job, &expected_output, Some(1)).await;
        held
    };

    let output = final_probe_output(&handle, Duration::from_secs(30), block_lookup).await;
    assert_eq!(output, expected_output);
    side_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}

async fn final_probe_output(
    handle: &WorkflowRunHandle,
    poll_interval: Duration,
    block_lookup: impl Future<Output = sqlx::pool::PoolConnection<sqlx::Postgres>>,
) -> Value {
    let timeout = Duration::from_secs(5);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut wait = std::pin::pin!(handle.get_result(WorkflowRunWaitOptions {
        timeout: Some(timeout),
        poll_interval,
    }));
    let held = tokio::select! {
        biased;
        result = &mut wait => panic!("wait finished before lookup was blocked: {result:?}"),
        held = block_lookup => held,
    };

    // With the only connection held, advancing past the deadline cannot race
    // database I/O or consume the final probe's 250 ms budget on a slow write.
    tokio::time::pause();
    let pending = tokio::time::timeout_at(deadline + Duration::from_millis(20), &mut wait).await;
    tokio::time::resume();
    assert!(pending.is_err(), "final probe must wait for the connection");
    drop(held);

    tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .expect("final probe should not stall")
        .expect("final probe should observe the committed result")
        .result
}

#[tokio::test]
async fn workflow_handle_timeout_covers_initial_result_lookup() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_timeout_initial_lookup", 1).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let held_connection = pool.acquire().await.expect("hold only pool connection");
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        handle.get_result(WorkflowRunWaitOptions {
            timeout: Some(Duration::from_millis(100)),
            poll_interval: Duration::from_secs(30),
        }),
    )
    .await
    .expect("initial lookup should be bounded by workflow wait timeout")
    .expect_err("pending declared result should time out while pool is saturated");
    assert!(matches!(error, WorkflowRunHandleError::Timeout));
    drop(held_connection);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_reports_missing_result_output() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_missing_result_output", 8).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-missing-output").await;
    complete_job_success(
        &pool,
        job.id,
        job.run_number,
        job.attempt,
        job.worker_id.as_deref().expect("claimed worker"),
        None,
    )
    .await
    .expect("complete result job without output");

    let error = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect_err("missing result output should fail");
    assert!(matches!(error, WorkflowRunHandleError::ResultMissing));
    assert_eq!(error.code(), "workflow.result_missing");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_reports_unsuccessful_terminal_run() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_unsuccessful_terminal", 8).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-unsuccessful-terminal").await;
    complete_job_failure_with_outcome_for_lease(
        &pool,
        JobLeaseIdentity::new(
            job.id,
            job.run_number,
            job.attempt,
            job.worker_id.as_deref().expect("claimed worker"),
        ),
        &JobFailureUpdate {
            kind: JobFailureUpdateKind::Terminal,
            code: "job.test.terminal_failure",
            message: "result step failed terminally",
        },
    )
    .await
    .expect("fail result job terminally");

    let error = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect_err("failed run should not produce a result");
    assert!(matches!(
        error,
        WorkflowRunHandleError::UnsuccessfulTerminal {
            status: WorkflowRunStatus::CompletedWithErrors,
        }
    ));
    assert_eq!(error.code(), "workflow.result_unsuccessful_terminal");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn cancel_after_success_preserves_workflow_result() {
    let (pool, database) = setup_ephemeral_pool("workflow_result_cancel_after_success", 8).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;

    let job = claim_result_job(&pool, "worker-cancel-after-success").await;
    let output = json!({"artifact_id": "artifact_456"});
    complete_result_job(&pool, &job, &output, None).await;

    let before_cancel = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect("result should be available before cancel");
    assert_eq!(before_cancel.result, output);

    let mut tx = pool.begin().await.expect("begin cancel tx");
    let cancel_result = cancel_workflow_run_tx(
        &mut tx,
        handle.workflow_run_id,
        None,
        Some("test.cancel_after_success"),
        None,
        None,
    )
    .await
    .expect("cancel terminal workflow should return existing run");
    tx.commit().await.expect("commit cancel tx");
    assert_eq!(cancel_result.status, WorkflowRunStatus::Succeeded);

    let after_cancel = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect("result should remain available after terminal cancel");
    assert_eq!(after_cancel.result, output);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_result_output_is_idempotent_and_conflicts_on_change() {
    let (pool, database) = setup_ephemeral_pool("workflow_external_result_output", 8).await;

    let handle = enqueue_external_workflow(&pool, Some("approval")).await;

    let output = json!({"approved_by": "service"});
    let changed_output = json!({"approved_by": "other"});
    let input = CompleteExternalWorkflowStepInput {
        workflow_run_id: handle.workflow_run_id,
        organization_id: None,
        step_key: StepKey::new("approval"),
        outcome: ExternalWorkflowStepTerminalOutcome::Succeeded {
            output: Some(&output),
        },
        status_reason: Some("approved"),
        last_error_code: Some("approval.recorded"),
        last_error_message: Some("Approval was recorded with prior warning metadata."),
    };
    assert_idempotent_completion(&pool, &input, WorkflowStepStatus::Succeeded, Some(&output)).await;

    let steps = list_workflow_steps(&pool, None, handle.workflow_run_id)
        .await
        .expect("list workflow steps after external completion");
    let approval = steps
        .iter()
        .find(|step| step.step_key.as_str() == "approval")
        .expect("approval step should be listed");
    assert_eq!(approval.output.as_ref(), Some(&output));

    assert_changed_completion_conflicts(&pool, &input, ExternalWorkflowStepTerminalOutcome::Failed)
        .await;

    let conflicting = CompleteExternalWorkflowStepInput {
        outcome: ExternalWorkflowStepTerminalOutcome::Succeeded {
            output: Some(&changed_output),
        },
        ..input
    };
    let error = complete_external_workflow_step(&pool, &conflicting)
        .await
        .expect_err("changed external output should conflict");
    assert_eq!(
        query_error_code(&error),
        Some("workflow.external_step_conflicting_output_retry")
    );

    let result = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect("external result should be materialized");
    assert_eq!(result.result, output);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_result_output_idempotency_uses_jsonb_semantics() {
    let (pool, database) = setup_ephemeral_pool("workflow_external_result_jsonb_output", 8).await;

    let handle = enqueue_external_workflow(&pool, Some("approval")).await;

    let output = json!({"score": 1});
    let equivalent_output: Value =
        serde_json::from_str(r#"{"score":1.0}"#).expect("parse equivalent json number");
    let input = CompleteExternalWorkflowStepInput {
        workflow_run_id: handle.workflow_run_id,
        organization_id: None,
        step_key: StepKey::new("approval"),
        outcome: ExternalWorkflowStepTerminalOutcome::Succeeded {
            output: Some(&output),
        },
        status_reason: Some("approved"),
        last_error_code: None,
        last_error_message: None,
    };
    complete_external_workflow_step(&pool, &input)
        .await
        .expect("first external completion succeeds");

    let equivalent_retry = CompleteExternalWorkflowStepInput {
        outcome: ExternalWorkflowStepTerminalOutcome::Succeeded {
            output: Some(&equivalent_output),
        },
        ..input
    };
    complete_external_workflow_step(&pool, &equivalent_retry)
        .await
        .expect("jsonb-equivalent external output should be idempotent");

    let result = handle
        .get_result(WorkflowRunWaitOptions::default())
        .await
        .expect("external result should be materialized");
    assert_eq!(result.result, output);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_failed_completion_metadata_is_idempotent_and_conflicts_on_change() {
    let (pool, database) = setup_ephemeral_pool("workflow_external_failed_metadata", 8).await;

    let handle = enqueue_external_workflow(&pool, None).await;

    let input = CompleteExternalWorkflowStepInput {
        workflow_run_id: handle.workflow_run_id,
        organization_id: None,
        step_key: StepKey::new("approval"),
        outcome: ExternalWorkflowStepTerminalOutcome::Failed,
        status_reason: Some("approval.rejected"),
        last_error_code: Some("approval.rejected"),
        last_error_message: Some("Approval was rejected."),
    };
    assert_idempotent_completion(&pool, &input, WorkflowStepStatus::Failed, None).await;

    assert_changed_completion_conflicts(
        &pool,
        &input,
        ExternalWorkflowStepTerminalOutcome::Canceled,
    )
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_canceled_completion_metadata_is_idempotent_and_conflicts_on_change() {
    let (pool, database) = setup_ephemeral_pool("workflow_external_canceled_metadata", 8).await;

    let handle = enqueue_external_workflow(&pool, None).await;

    let input = CompleteExternalWorkflowStepInput {
        workflow_run_id: handle.workflow_run_id,
        organization_id: None,
        step_key: StepKey::new("approval"),
        outcome: ExternalWorkflowStepTerminalOutcome::Canceled,
        status_reason: Some("approval.canceled"),
        last_error_code: Some("approval.canceled"),
        last_error_message: Some("Approval was canceled."),
    };
    assert_idempotent_completion(&pool, &input, WorkflowStepStatus::Canceled, None).await;

    assert_changed_completion_conflicts(
        &pool,
        &input,
        ExternalWorkflowStepTerminalOutcome::Succeeded { output: None },
    )
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_handle_scope_controls_run_visibility() {
    let (pool, database) = setup_ephemeral_pool("workflow_handle_scope_visibility", 8).await;
    let handle = enqueue_job_workflow(&pool, Some("result")).await;
    assert_eq!(handle.scope, WorkflowRunReadScope::Global);
    let legacy_scope = WorkflowRunHandleScope::Global;
    assert_eq!(
        legacy_scope, handle.scope,
        "legacy handle scope alias remains valid"
    );

    let status = handle.get_status().await.expect("load status in scope");
    assert_eq!(status, Some(WorkflowRunStatus::Running));
    let run = handle
        .get_run()
        .await
        .expect("load run in scope")
        .expect("run should be visible in its own scope");
    assert_eq!(run.id, handle.workflow_run_id);
    assert_eq!(run.status, WorkflowRunStatus::Running);
    assert_eq!(
        run.result_step_key.as_ref().map(|key| key.as_str()),
        Some("result")
    );

    let admin = workflow_run_handle(&pool, WorkflowRunReadScope::Admin, handle.workflow_run_id);
    assert_eq!(
        admin.get_status().await.expect("load status as admin"),
        Some(WorkflowRunStatus::Running)
    );
    assert!(
        admin
            .get_run()
            .await
            .expect("load run as admin")
            .is_some_and(|run| run.id == handle.workflow_run_id)
    );

    let mismatched_scope = WorkflowRunReadScope::Organization(Uuid::from_u128(0x5C09E));
    let mismatched = workflow_run_handle(&pool, mismatched_scope, handle.workflow_run_id);
    assert_eq!(
        mismatched
            .get_status()
            .await
            .expect("status query with mismatched scope"),
        None
    );
    assert!(
        mismatched
            .get_run()
            .await
            .expect("run query with mismatched scope")
            .is_none()
    );

    let error = retrieve_workflow_run_handle(&pool, mismatched_scope, handle.workflow_run_id)
        .await
        .expect_err("mismatched scope should not retrieve a handle");
    assert!(matches!(error, WorkflowRunHandleError::NotFound));
    assert_eq!(error.code(), "workflow.run_not_found");

    retrieve_workflow_run_handle(&pool, WorkflowRunReadScope::Global, handle.workflow_run_id)
        .await
        .expect("matching scope should retrieve the handle");

    teardown_ephemeral_pool(pool, database).await;
}

fn query_error_code(error: &runledger_postgres::Error) -> Option<&'static str> {
    match error {
        runledger_postgres::Error::QueryError(query_error) => Some(query_error.code()),
        runledger_postgres::Error::ConfigError(_)
        | runledger_postgres::Error::ConnectionError(_)
        | runledger_postgres::Error::MigrationError(_)
        | runledger_postgres::Error::CommitUnconfirmed(_)
        | runledger_postgres::Error::RollbackFailure(_) => None,
    }
}

async fn assert_idempotent_completion(
    pool: &PgPool,
    input: &CompleteExternalWorkflowStepInput<'_>,
    status: WorkflowStepStatus,
    output: Option<&Value>,
) {
    for attempt in ["initial completion", "identical retry"] {
        let step = complete_external_workflow_step(pool, input)
            .await
            .expect(attempt);
        assert_eq!(step.status, status);
        assert_eq!(step.status_reason.as_deref(), input.status_reason);
        assert_eq!(step.last_error_code.as_deref(), input.last_error_code);
        assert_eq!(step.last_error_message.as_deref(), input.last_error_message);
        assert_eq!(step.output.as_ref(), output);
    }
}

async fn assert_changed_completion_conflicts(
    pool: &PgPool,
    input: &CompleteExternalWorkflowStepInput<'_>,
    changed_outcome: ExternalWorkflowStepTerminalOutcome<'_>,
) {
    for (field, changed) in [
        (
            "status reason",
            CompleteExternalWorkflowStepInput {
                status_reason: Some("approval.changed"),
                ..*input
            },
        ),
        (
            "error code",
            CompleteExternalWorkflowStepInput {
                last_error_code: Some("approval.changed"),
                ..*input
            },
        ),
        (
            "error message",
            CompleteExternalWorkflowStepInput {
                last_error_message: Some("Approval changed."),
                ..*input
            },
        ),
        (
            "terminal outcome",
            CompleteExternalWorkflowStepInput {
                outcome: changed_outcome,
                ..*input
            },
        ),
    ] {
        let error = complete_external_workflow_step(pool, &changed)
            .await
            .expect_err("changed completion should conflict");
        assert_eq!(
            query_error_code(&error),
            Some("workflow.external_step_conflicting_completion_retry"),
            "changed {field}"
        );
    }
}
