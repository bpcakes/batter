use std::time::Duration;

use runledger_core::jobs::{
    JobStatus, JobType, StepKey, WorkflowRunEnqueueBuilder, WorkflowStepEnqueue,
    WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::jobs::{
    AppendWorkflowStepsInput, CompleteExternalWorkflowStepInput,
    ExternalWorkflowStepTerminalOutcome, JobCompletionUpdate, JobContinuationUpdate, JobEnqueue,
    JobEnqueueIntent, JobFailureUpdate, JobFailureUpdateKind, JobOrdinaryProgressUpdate,
    JobPayloadUuidArrayFieldUpdate, JobPayloadUuidArrayFieldUpdateRejection, WorkflowRecoveryMode,
    WorkflowRecoveryRequest, WorkflowRunDbRecord, WorkflowRunMutationScope, append_workflow_steps,
    append_workflow_steps_tx, cancel_workflow_run_tx, claim_jobs, complete_external_workflow_step,
    complete_job_continuation_for_lease, complete_job_failure_with_outcome_for_lease,
    complete_job_success_for_lease, enqueue_job, enqueue_job_tx,
    enqueue_job_with_execution_resource, enqueue_job_with_outcome, enqueue_or_get_active_workflow,
    enqueue_workflow_run, list_workflow_steps, promote_job_enqueue_intents_for_types,
    reap_expired_leases_with_diagnostics, record_job_enqueue_intent, recover_workflow_run,
    update_job_ordinary_progress_for_lease, update_job_payload_uuid_array_field,
    update_workflow_step_and_pending_job_payload_tx,
};
use runledger_postgres::{DbPool, Error, QueryErrorKind};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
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
    // The stored request, which recovery and append retry read back, adds one level
    // around metadata and three levels around each step payload.
    const DEEPEST_METADATA: usize = DEEPEST_READABLE - 1;
    const DEEPEST_STEP: usize = DEEPEST_READABLE - 3;
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_workflow", 4).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let metadata = nested(DEEPEST_METADATA);
    let payload = nested(DEEPEST_STEP);
    let run = WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test"), &metadata)
        .step(external_step("gate", &payload))
        .try_build()
        .expect("build deepest run");
    let run = enqueue_workflow_run(&pool, &run)
        .await
        .expect("deepest accepted workflow metadata and step payload");
    let request: Value =
        sqlx::query_scalar("SELECT enqueue_request FROM workflow_runs WHERE id = $1")
            .bind(run.id)
            .fetch_one(&pool)
            .await
            .expect("the stored request stays readable");
    assert_eq!(request["metadata"], metadata);
    assert_eq!(request["steps"][0]["payload"], payload);

    for bad_metadata in unstorable()
        .into_iter()
        .chain([nested(DEEPEST_METADATA + 1)])
    {
        let ok_payload = json!({});
        let bad_run =
            WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test"), &bad_metadata)
                .step(external_step("gate", &ok_payload))
                .try_build()
                .expect("build bad metadata run");
        assert_invalid_json(
            enqueue_workflow_run(&pool, &bad_run).await,
            "enqueue metadata",
        );
    }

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

    for bad_mutation_metadata in &unstorable() {
        let ok_payload = json!({});
        let append = AppendWorkflowStepsInput {
            workflow_run_id: run.id,
            scope: SCOPE,
            mutation_key: "append-bad-meta",
            mutation_metadata: bad_mutation_metadata,
            append_window_step_key: StepKey::new("gate"),
            steps: vec![external_step("late", &ok_payload)],
        };
        assert_invalid_json(
            append_workflow_steps(&pool, &append).await,
            "append mutation_metadata",
        );
    }

    let mut lock_tx = pool.begin().await.expect("begin run lock tx");
    sqlx::query("SELECT id FROM workflow_runs WHERE id = $1 FOR UPDATE")
        .bind(run.id)
        .fetch_one(&mut *lock_tx)
        .await
        .expect("lock workflow run");
    let mut append_tx = pool.begin().await.expect("begin pre-lock append tx");
    let bad_meta = json!({"text": "a\u{0}b"});
    let ok_payload = json!({});
    let locked_append = AppendWorkflowStepsInput {
        workflow_run_id: run.id,
        scope: SCOPE,
        mutation_key: "append-before-lock",
        mutation_metadata: &bad_meta,
        append_window_step_key: StepKey::new("gate"),
        steps: vec![external_step("late", &ok_payload)],
    };
    assert_invalid_json(
        append_workflow_steps_tx(&mut append_tx, &locked_append).await,
        "append validates before locking",
    );
    append_tx.rollback().await.expect("end pre-lock append tx");
    lock_tx.rollback().await.expect("release run lock tx");

    let mut tx = pool.begin().await.expect("begin payload update");
    for value in unstorable().into_iter().chain([nested(DEEPEST_STEP + 1)]) {
        let nil = Uuid::nil();
        assert_invalid_json(
            update_workflow_step_and_pending_job_payload_tx(
                &mut tx, run.id, SCOPE, nil, nil, &value,
            )
            .await,
            "payload update",
        );
    }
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
    }
    tx.rollback().await.expect("end payload update");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_payload_update_enforces_recoverable_step_depth() {
    const DEEPEST_STEP: usize = DEEPEST_READABLE - 3;
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_workflow_recovery", 4).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let payload = nested(DEEPEST_STEP);
    let initial_payload = json!({"revision": "initial"});
    let job_step =
        WorkflowStepEnqueueBuilder::new(StepKey::new("work"), JOB_TYPE, &initial_payload)
            .try_build()
            .expect("build job step");
    let empty_metadata = json!({});
    let recoverable_enqueue =
        WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test.recover"), &empty_metadata)
            .step(job_step)
            .try_build()
            .expect("build recoverable run");
    let recoverable = enqueue_workflow_run(&pool, &recoverable_enqueue)
        .await
        .expect("enqueue recoverable run");
    let step = list_workflow_steps(&pool, None, recoverable.id)
        .await
        .expect("list steps")
        .into_iter()
        .next()
        .expect("work step");
    let job_id = step.job_id.expect("pending job id");

    let mut update_tx = pool.begin().await.expect("begin step payload update");
    assert_invalid_json(
        update_workflow_step_and_pending_job_payload_tx(
            &mut update_tx,
            recoverable.id,
            SCOPE,
            step.id,
            job_id,
            &nested(DEEPEST_STEP + 1),
        )
        .await,
        "payload update depth 125",
    );
    assert!(
        update_workflow_step_and_pending_job_payload_tx(
            &mut update_tx,
            recoverable.id,
            SCOPE,
            step.id,
            job_id,
            &payload,
        )
        .await
        .expect("update step payload to deepest recoverable depth")
    );
    cancel_workflow_run_tx(&mut update_tx, recoverable.id, SCOPE, None, None, None)
        .await
        .expect("cancel updated run");
    update_tx.commit().await.expect("commit update and cancel");

    let recovery = WorkflowRecoveryRequest::new(
        recoverable.id,
        "recover-deep-payload",
        WorkflowRecoveryMode::FullReplay,
        "verify 124-level updated payload remains recoverable",
    )
    .source_step_id(step.id);
    let recovered = recover_workflow_run(&pool, &recovery)
        .await
        .expect("recover run after 124-level payload update");
    let recovered_step = list_workflow_steps(&pool, None, recovered.run.id)
        .await
        .expect("list recovered steps")
        .into_iter()
        .next()
        .expect("recovered work step");
    assert_eq!(recovered_step.payload, payload);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn deepest_keyed_job_rejects_admin_payload_update_without_decode_error() {
    let (pool, database) = setup_ephemeral_pool("postgres_stored_json_admin_keyed", 2).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let org_id = Uuid::now_v7();
    let deepest = nested(DEEPEST_READABLE);
    let enqueue = JobEnqueue {
        organization_id: Some(org_id),
        idempotency_key: Some("deep-keyed-admin"),
        ..test_job(JOB_TYPE, &deepest)
    };
    let job_id = enqueue_job(&pool, &enqueue)
        .await
        .expect("enqueue deepest keyed job");

    let outcome = update_job_payload_uuid_array_field(&pool, org_id, job_id, JOB_TYPE, "ids", &[])
        .await
        .expect("admin payload update should reject cleanly rather than fail decoding");
    assert_eq!(
        outcome,
        JobPayloadUuidArrayFieldUpdate::Rejected {
            reason: JobPayloadUuidArrayFieldUpdateRejection::IdempotentRequestSnapshot,
        }
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn owned_write_wrappers_validate_json_before_acquiring_a_connection() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .expect("lazy pool");
    pool.close().await;
    let bad = json!({"text": "a\u{0}b"});
    let ok = json!({});

    assert_invalid_json(
        enqueue_job(&pool, &test_job(JOB_TYPE, &bad)).await,
        "enqueue_job",
    );
    assert_invalid_json(
        enqueue_job_with_outcome(&pool, &test_job(JOB_TYPE, &bad)).await,
        "enqueue_job_with_outcome",
    );
    assert_invalid_json(
        enqueue_job_with_execution_resource(&pool, &test_job(JOB_TYPE, &bad), "res").await,
        "enqueue_job_with_execution_resource",
    );

    let run = WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test"), &bad)
        .step(external_step("gate", &ok))
        .try_build()
        .expect("build run");
    assert_invalid_json(
        enqueue_workflow_run(&pool, &run).await,
        "enqueue_workflow_run",
    );

    let active_run = WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test"), &ok)
        .active_key("active")
        .step(external_step("gate", &bad))
        .try_build()
        .expect("build active run");
    assert_invalid_json(
        enqueue_or_get_active_workflow(&pool, &active_run).await,
        "enqueue_or_get_active_workflow",
    );

    let append = AppendWorkflowStepsInput {
        workflow_run_id: Uuid::nil(),
        scope: SCOPE,
        mutation_key: "append-closed",
        mutation_metadata: &bad,
        append_window_step_key: StepKey::new("gate"),
        steps: vec![external_step("late", &ok)],
    };
    assert_invalid_json(
        append_workflow_steps(&pool, &append).await,
        "append_workflow_steps",
    );

    let external = CompleteExternalWorkflowStepInput {
        workflow_run_id: Uuid::nil(),
        scope: SCOPE,
        step_key: StepKey::new("gate"),
        outcome: ExternalWorkflowStepTerminalOutcome::Succeeded { output: Some(&bad) },
        status_reason: None,
        last_error_code: None,
        last_error_message: None,
    };
    assert_invalid_json(
        complete_external_workflow_step(&pool, &external).await,
        "complete_external_workflow_step",
    );
}
