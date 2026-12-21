use crate::support::register_test_job_definition;
use runledger_core::jobs::{
    JobType, StepKey, WorkflowRunEnqueueBuilder, WorkflowRunStatus, WorkflowStepEnqueueBuilder,
    WorkflowType,
};
use runledger_postgres::jobs::{
    AppendWorkflowStepsInput, CompleteExternalWorkflowStepInput,
    ExternalWorkflowStepTerminalOutcome, WorkflowRunDbRecord, WorkflowRunMutationScope,
    append_workflow_steps_tx, cancel_workflow_run_tx, complete_external_workflow_step_tx,
    enqueue_workflow_run, list_workflow_step_keys_for_update_tx, list_workflow_steps,
    update_workflow_step_and_pending_job_payload_tx,
};
use runledger_postgres::{DbPool, DbTx, Error, Result};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::types::Uuid;

const JOB_TYPE: &str = "jobs.test.mutation_scope";
const OWNER: Uuid = Uuid::from_u128(12_001);
const OTHER: Uuid = Uuid::from_u128(12_002);

async fn enqueue(pool: &DbPool, organization_id: Option<Uuid>) -> WorkflowRunDbRecord {
    let payload = json!({"original": true});
    let gate = WorkflowStepEnqueueBuilder::new_external(StepKey::new("gate"), &payload)
        .try_build()
        .expect("build gate");
    let work =
        WorkflowStepEnqueueBuilder::new(StepKey::new("work"), JobType::new(JOB_TYPE), &payload)
            .try_build()
            .expect("build work");
    let builder =
        WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test.mutation_scope"), &payload);
    let builder = match organization_id {
        Some(organization_id) => builder.organization_id(organization_id),
        None => builder,
    };
    let workflow = builder
        .step(gate)
        .step(work)
        .try_build()
        .expect("build run");
    enqueue_workflow_run(pool, &workflow)
        .await
        .expect("enqueue run")
}

async fn update_payload(
    tx: &mut DbTx<'_>,
    pool: &DbPool,
    run_id: Uuid,
    scope: WorkflowRunMutationScope,
) -> Result<bool> {
    let work = list_workflow_steps(pool, None, run_id)
        .await?
        .into_iter()
        .find(|step| step.step_key.as_str() == "work")
        .expect("work step");
    let job_id = work.job_id.expect("work job");
    let payload = json!({"original": false});
    update_workflow_step_and_pending_job_payload_tx(tx, run_id, scope, work.id, job_id, &payload)
        .await
}

async fn append(tx: &mut DbTx<'_>, run_id: Uuid, scope: WorkflowRunMutationScope) -> Result<usize> {
    let payload = json!({});
    let step = WorkflowStepEnqueueBuilder::new_external(StepKey::new("late"), &payload)
        .depends_on_success(&[StepKey::new("gate")])
        .try_build()
        .expect("build appended step");
    let appended = append_workflow_steps_tx(
        tx,
        &AppendWorkflowStepsInput {
            workflow_run_id: run_id,
            scope,
            mutation_key: "append-late",
            mutation_metadata: &payload,
            append_window_step_key: StepKey::new("gate"),
            steps: vec![step],
        },
    )
    .await?;
    Ok(appended.appended_steps.len())
}

async fn complete(tx: &mut DbTx<'_>, run_id: Uuid, scope: WorkflowRunMutationScope) -> Result<()> {
    complete_external_workflow_step_tx(
        tx,
        &CompleteExternalWorkflowStepInput {
            workflow_run_id: run_id,
            scope,
            step_key: StepKey::new("gate"),
            outcome: ExternalWorkflowStepTerminalOutcome::Succeeded { output: None },
            status_reason: None,
            last_error_code: None,
            last_error_message: None,
        },
    )
    .await
    .map(drop)
}

fn assert_code<T>(result: Result<T>, expected: &str) {
    match result {
        Err(Error::QueryError(error)) => assert_eq!(error.code(), expected),
        Err(other) => panic!("expected query error {expected}, got {other}"),
        Ok(_) => panic!("a run outside the scope was mutated"),
    }
}

async fn snapshot(pool: &DbPool, run_id: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
             (SELECT to_jsonb(wr) FROM workflow_runs wr WHERE wr.id = $1),
             (SELECT jsonb_agg(to_jsonb(ws) ORDER BY ws.id)
              FROM workflow_steps ws WHERE ws.workflow_run_id = $1),
             (SELECT jsonb_agg(to_jsonb(jq) ORDER BY jq.id)
              FROM job_queue jq JOIN workflow_steps ws ON ws.job_id = jq.id
              WHERE ws.workflow_run_id = $1))",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .expect("snapshot run")
}

async fn assert_refused(pool: &DbPool, run: &WorkflowRunDbRecord, scope: WorkflowRunMutationScope) {
    let before = snapshot(pool, run.id).await;
    let mut tx = pool.begin().await.expect("begin refused mutations");
    assert_code(
        cancel_workflow_run_tx(&mut tx, run.id, scope, None, None, None).await,
        "workflow.run_not_found",
    );
    assert_code(
        list_workflow_step_keys_for_update_tx(&mut tx, run.id, scope).await,
        "workflow.run_not_found",
    );
    assert_code(
        append(&mut tx, run.id, scope).await,
        "workflow.run_not_found",
    );
    assert_code(
        complete(&mut tx, run.id, scope).await,
        "workflow.external_step_not_found",
    );
    assert!(
        !update_payload(&mut tx, pool, run.id, scope)
            .await
            .expect("scoped payload update")
    );
    tx.commit().await.expect("commit refused mutations");
    assert_eq!(snapshot(pool, run.id).await, before, "{scope:?}");
}

async fn assert_applied(pool: &DbPool, run: &WorkflowRunDbRecord, scope: WorkflowRunMutationScope) {
    let mut tx = pool.begin().await.expect("begin scoped mutations");
    assert!(
        update_payload(&mut tx, pool, run.id, scope)
            .await
            .expect("update payload")
    );
    assert_eq!(append(&mut tx, run.id, scope).await.expect("append"), 1);
    complete(&mut tx, run.id, scope)
        .await
        .expect("complete gate");
    assert_eq!(
        list_workflow_step_keys_for_update_tx(&mut tx, run.id, scope)
            .await
            .expect("list step keys")
            .len(),
        3
    );
    let canceled = cancel_workflow_run_tx(&mut tx, run.id, scope, None, None, None)
        .await
        .expect("cancel run");
    assert_eq!(canceled.status, WorkflowRunStatus::Canceled);
    tx.commit().await.expect("commit scoped mutations");
}

#[tokio::test]
async fn workflow_mutations_reach_only_runs_inside_their_scope() {
    let (pool, database) = setup_ephemeral_pool("postgres_workflow_mutation_scope", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let owned = enqueue(&pool, Some(OWNER)).await;
    let global = enqueue(&pool, None).await;
    assert_eq!(
        WorkflowRunMutationScope::exact(Some(OWNER)),
        WorkflowRunMutationScope::Organization(OWNER)
    );
    assert_eq!(
        WorkflowRunMutationScope::exact(None),
        WorkflowRunMutationScope::Global
    );
    for scope in [
        WorkflowRunMutationScope::Global,
        WorkflowRunMutationScope::exact(None),
        WorkflowRunMutationScope::Organization(OTHER),
        WorkflowRunMutationScope::exact(Some(OTHER)),
    ] {
        assert_refused(&pool, &owned, scope).await;
    }
    for scope in [
        WorkflowRunMutationScope::Organization(OWNER),
        WorkflowRunMutationScope::exact(Some(OWNER)),
    ] {
        assert_refused(&pool, &global, scope).await;
    }

    assert_applied(
        &pool,
        &owned,
        WorkflowRunMutationScope::exact(owned.organization_id),
    )
    .await;
    assert_applied(
        &pool,
        &global,
        WorkflowRunMutationScope::exact(global.organization_id),
    )
    .await;
    for organization_id in [Some(OWNER), None] {
        let run = enqueue(&pool, organization_id).await;
        assert_applied(&pool, &run, WorkflowRunMutationScope::Admin).await;
    }

    teardown_ephemeral_pool(pool, database).await;
}
