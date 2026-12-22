use std::time::Duration;

use runledger_core::jobs::{
    JobStatus, JobType, StepKey, WorkflowRunEnqueueBuilder, WorkflowStepEnqueue,
    WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::jobs::{
    AppendWorkflowStepsInput, CompleteExternalWorkflowStepInput,
    ExternalWorkflowStepTerminalOutcome, JobCompletionUpdate, JobContinuationUpdate,
    JobEnqueueIntent, JobFailureUpdate, JobFailureUpdateKind, JobOrdinaryProgressUpdate,
    WorkflowRunDbRecord, WorkflowRunMutationScope, append_workflow_steps, claim_jobs,
    complete_external_workflow_step, complete_job_continuation_for_lease,
    complete_job_failure_with_outcome_for_lease, complete_job_success_for_lease, enqueue_job_tx,
    enqueue_workflow_run, promote_job_enqueue_intents_for_types,
    reap_expired_leases_with_diagnostics, record_job_enqueue_intent,
    update_job_ordinary_progress_for_lease, update_workflow_step_and_pending_job_payload_tx,
};
use runledger_postgres::{DbPool, Error, QueryErrorKind};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::types::Uuid;

use crate::support::{
    claim_one_job, claimed_lease, enqueue_test_job, expire_lease, load_job,
    register_test_job_definition, test_job,
};

const JOB_TYPE: JobType<'static> = JobType::new("jobs.test.stored_json");
const DEEPEST_READABLE: usize = 127;
const SCOPE: WorkflowRunMutationScope = WorkflowRunMutationScope::Global;

fn nested(depth: usize) -> Value {
    (0..depth).fold(json!(1), |inner, _| json!([inner]))
}

fn unstorable() -> [Value; 3] {
    [
        nested(DEEPEST_READABLE + 1),
        json!({"text": "a\u{0}b"}),
        json!({"a\u{0}b": 1}),
    ]
}

fn assert_invalid_json<T: std::fmt::Debug>(result: Result<T, Error>, site: &str) {
    let Err(Error::QueryError(error)) = result else {
        panic!("{site}: expected a rejected value, got {result:?}");
    };
    assert_eq!(error.kind(), Some(QueryErrorKind::JobInvalidJson), "{site}");
    assert_eq!(error.code(), "job.invalid_json", "{site}");
}

#[tokio::test]
async fn the_largest_finite_numbers_are_claimable() {
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_numbers", 2).await;
    let payload = json!([f64::MAX, f64::MIN]);
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    enqueue_test_job(&pool, JOB_TYPE.as_str(), None, &payload).await;

    let claimed = claim_jobs(&pool, "worker", 60, 1)
        .await
        .expect("claim the largest finite numbers");
    assert_eq!(claimed[0].payload, payload);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn deepest_accepted_payload_is_claimable_and_the_next_level_never_enters_the_queue() {
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_enqueue", 2).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let deepest = nested(DEEPEST_READABLE);

    let mut tx = pool.begin().await.expect("begin caller transaction");
    for payload in unstorable() {
        assert_invalid_json(
            enqueue_job_tx(&mut tx, &test_job(JOB_TYPE, &payload)).await,
            "enqueue",
        );
        let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "intent");
        assert_invalid_json(record_job_enqueue_intent(&pool, &intent).await, "intent");
    }
    enqueue_job_tx(&mut tx, &test_job(JOB_TYPE, &deepest))
        .await
        .expect("a rejected value leaves the caller transaction usable");
    tx.commit().await.expect("commit caller transaction");

    let intent = JobEnqueueIntent::new(JOB_TYPE, &deepest, "intent");
    let _ = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("record the deepest accepted intent");
    promote_job_enqueue_intents_for_types(&pool, &[JOB_TYPE], 10)
        .await
        .expect("promote the deepest accepted intent");

    let claimed = claim_jobs(&pool, "worker", 60, 10)
        .await
        .expect("claim every queued job");
    assert_eq!(claimed.len(), 2);
    assert!(claimed.iter().all(|job| job.payload == deepest));
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn lease_writes_reject_unstorable_values_and_keep_the_lease_reapable() {
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_lease", 2).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let id = enqueue_test_job(&pool, JOB_TYPE.as_str(), None, &json!({})).await;
    let job = claim_one_job(&pool, "worker").await;
    let lease = claimed_lease(&job);

    for value in &unstorable() {
        let progress = JobOrdinaryProgressUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: Some(value),
        };
        assert_invalid_json(
            update_job_ordinary_progress_for_lease(&pool, lease, &progress).await,
            "progress",
        );
        for (checkpoint, output) in [(Some(value), None), (None, Some(value))] {
            let completion = JobCompletionUpdate {
                progress_done: None,
                progress_total: None,
                checkpoint,
                output,
            };
            assert_invalid_json(
                complete_job_success_for_lease(&pool, lease, Some(&completion)).await,
                "success",
            );
        }
        let continuation = JobContinuationUpdate {
            delay: Duration::ZERO,
            progress_done: None,
            progress_total: None,
            checkpoint: Some(value),
        };
        assert_invalid_json(
            complete_job_continuation_for_lease(&pool, lease, &continuation).await,
            "continuation",
        );
    }

    expire_lease(&pool, id).await;
    let reaped = reap_expired_leases_with_diagnostics(&pool, 10, 1_000)
        .await
        .expect("reap");
    assert_eq!(reaped.summary.processed, 1);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn failure_message_with_nul_is_stored_with_a_replacement_character() {
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_failure", 2).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let id = enqueue_test_job(&pool, JOB_TYPE.as_str(), None, &json!({})).await;
    let job = claim_one_job(&pool, "worker").await;
    let failure = JobFailureUpdate {
        kind: JobFailureUpdateKind::Terminal,
        code: "jobs.bad_input",
        message: "upstream said a\0b",
    };
    let outcome = complete_job_failure_with_outcome_for_lease(&pool, claimed_lease(&job), &failure)
        .await
        .expect("persist failure");

    assert_eq!(outcome.failure_message, "upstream said a\u{fffd}b");
    let stored = load_job(&pool, id).await;
    assert_eq!(stored.status, JobStatus::DeadLettered);
    assert_eq!(stored.last_error_code.as_deref(), Some("jobs.bad_input"));
    assert_eq!(stored.last_error_message, Some(outcome.failure_message));
    teardown_ephemeral_pool(pool, database).await;
}

fn external_step<'a>(key: &'a str, payload: &'a Value) -> WorkflowStepEnqueue<'a> {
    WorkflowStepEnqueueBuilder::new_external(StepKey::new(key), payload)
        .try_build()
        .expect("build step")
}

async fn enqueue_gate(pool: &DbPool, payload: &Value) -> Result<WorkflowRunDbRecord, Error> {
    let metadata = json!({});
    let run = WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test"), &metadata)
        .step(external_step("gate", payload))
        .try_build()
        .expect("build run");
    enqueue_workflow_run(pool, &run).await
}

#[tokio::test]
async fn workflow_writes_reject_unstorable_values() {
    // The stored request, which recovery and append retry read back, adds three levels.
    const DEEPEST_STEP: usize = DEEPEST_READABLE - 3;
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_workflow", 2).await;
    let payload = nested(DEEPEST_STEP);
    let run = enqueue_gate(&pool, &payload)
        .await
        .expect("deepest accepted step payload");
    let request: Value =
        sqlx::query_scalar("SELECT enqueue_request FROM workflow_runs WHERE id = $1")
            .bind(run.id)
            .fetch_one(&pool)
            .await
            .expect("the stored request stays readable");
    assert_eq!(request["steps"][0]["payload"], payload);

    for payload in unstorable().into_iter().chain([nested(DEEPEST_STEP + 1)]) {
        assert_invalid_json(enqueue_gate(&pool, &payload).await, "enqueue");
        let append = AppendWorkflowStepsInput {
            workflow_run_id: run.id,
            scope: SCOPE,
            mutation_key: "append-late",
            mutation_metadata: &json!({}),
            append_window_step_key: StepKey::new("gate"),
            steps: vec![external_step("late", &payload)],
        };
        assert_invalid_json(append_workflow_steps(&pool, &append).await, "append");
    }

    let mut tx = pool.begin().await.expect("begin payload update");
    for value in &unstorable() {
        let completion = CompleteExternalWorkflowStepInput {
            workflow_run_id: run.id,
            scope: SCOPE,
            step_key: StepKey::new("gate"),
            outcome: ExternalWorkflowStepTerminalOutcome::Succeeded {
                output: Some(value),
            },
            status_reason: None,
            last_error_code: None,
            last_error_message: None,
        };
        assert_invalid_json(
            complete_external_workflow_step(&pool, &completion).await,
            "external completion",
        );
        let nil = Uuid::nil();
        assert_invalid_json(
            update_workflow_step_and_pending_job_payload_tx(
                &mut tx, run.id, SCOPE, nil, nil, value,
            )
            .await,
            "payload update",
        );
    }
    tx.rollback().await.expect("end payload update");
    teardown_ephemeral_pool(pool, database).await;
}
