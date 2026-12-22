use super::*;
use std::sync::LazyLock;

use runledger_postgres::jobs::{
    AppendWorkflowStepsInput, AppendWorkflowStepsOutcome, WorkflowRunDbRecord,
    WorkflowRunMutationScope, append_workflow_steps, append_workflow_steps_tx,
    complete_external_workflow_step,
};

static MUTATION_METADATA: LazyLock<Value> = LazyLock::new(|| json!({}));

async fn enqueue_gate(pool: &sqlx::PgPool, name: &str, kind: &str) -> WorkflowRunDbRecord {
    let payload = json!({"kind": kind});
    let metadata = json!({"source": "test"});
    let workflow = gated_workflow(WorkflowType::new(name), &metadata, &payload)
        .try_build()
        .expect("build workflow");
    enqueue_workflow_run(pool, &workflow)
        .await
        .expect("enqueue workflow")
}

fn append_input<'a>(
    run: &WorkflowRunDbRecord,
    key: &'a str,
    payload: &'a Value,
) -> AppendWorkflowStepsInput<'a> {
    AppendWorkflowStepsInput {
        workflow_run_id: run.id,
        scope: WorkflowRunMutationScope::exact(run.organization_id),
        mutation_key: key,
        mutation_metadata: &MUTATION_METADATA,
        append_window_step_key: StepKey::new("gate"),
        steps: vec![external_step("appended", payload)],
    }
}

#[tokio::test]
async fn append_workflow_steps_rejects_conflicting_retry() {
    let (pool, database) = setup_ephemeral_pool("workflow_append_conflicting_retry", 8).await;

    let run = enqueue_gate(
        &pool,
        "workflow.test.append_conflicting_retry",
        "append-conflict",
    )
    .await;

    let first_payload = json!({"kind": "first"});
    let changed_payload = json!({"kind": "changed"});

    append_workflow_steps(
        &pool,
        &append_input(&run, "append-conflict", &first_payload),
    )
    .await
    .expect("first append succeeds");

    let error = append_workflow_steps(
        &pool,
        &append_input(&run, "append-conflict", &changed_payload),
    )
    .await
    .expect_err("conflicting append retry should be rejected");

    assert_eq!(
        query_error_code(&error),
        Some("workflow.append_conflicting_retry")
    );
    assert_public_error_does_not_expose(&error, "append-conflict");
    let runledger_postgres::Error::QueryError(query_error) = &error else {
        panic!("expected query error");
    };
    assert!(query_error.internal_message().contains("append-conflict"));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn append_workflow_steps_matches_legacy_persisted_request_shape() {
    let (pool, database) = setup_ephemeral_pool("workflow_append_legacy_retry", 8).await;
    assert_postgres_18(&pool, "workflow append legacy retry").await;

    let organization_id = Uuid::now_v7();
    let workflow_type = WorkflowType::new("workflow.test.append_legacy_retry");
    let gate_payload = json!({"kind": "append-legacy-gate"});
    let metadata = json!({"source": "test"});
    let workflow = gated_workflow(workflow_type, &metadata, &gate_payload)
        .organization_id(organization_id)
        .try_build()
        .expect("build workflow");
    let run = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("enqueue workflow");

    let append_payload = json!({"kind": "append-legacy"});
    let input = append_input(&run, "append-legacy", &append_payload);

    let first = append_workflow_steps(&pool, &input)
        .await
        .expect("first append succeeds");
    assert_eq!(first.outcome, AppendWorkflowStepsOutcome::Appended);

    sqlx::query(
        "UPDATE workflow_run_mutations
         SET request = jsonb_set(
             jsonb_set(
                 (request - 'append_window_step_key') #- '{steps,0,organization_id}',
                 '{future_root_field}',
                 'true'::jsonb
             ),
             '{steps,0,future_step_field}',
             'true'::jsonb
         )
         WHERE workflow_run_id = $1
           AND mutation_key = $2",
    )
    .bind(run.id)
    .bind("append-legacy")
    .execute(&pool)
    .await
    .expect("rewrite mutation request into a legacy-compatible shape");

    let retry = append_workflow_steps(&pool, &input)
        .await
        .expect("legacy-shaped identical retry returns existing mutation");
    assert_eq!(retry.outcome, AppendWorkflowStepsOutcome::AlreadyApplied);
    assert_eq!(retry.appended_steps[0].id, first.appended_steps[0].id);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn append_workflow_steps_tx_rejects_non_read_committed_transaction() {
    let (pool, database) = setup_ephemeral_pool("workflow_append_isolation", 8).await;

    let run = enqueue_gate(
        &pool,
        "workflow.test.append_isolation",
        "append-isolation-gate",
    )
    .await;

    let append_payload = json!({"kind": "append-isolation"});
    let input = append_input(&run, "append-isolation", &append_payload);

    let mut tx = repeatable_read(&pool).await;
    let error = append_workflow_steps_tx(&mut tx, &input)
        .await
        .expect_err("append mutation should reject non-read-committed isolation");
    assert_eq!(
        query_error_code(&error),
        Some("workflow.append_unsupported_isolation")
    );
    tx.rollback().await.expect("rollback repeatable read tx");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn append_workflow_steps_release_conflict_can_be_committed_without_partial_mutation() {
    let (pool, database) = setup_ephemeral_pool("workflow_append_release_conflict_commit", 8).await;

    let run = enqueue_gate(
        &pool,
        "workflow.test.append_release_conflict_commit",
        "append-release-conflict-gate",
    )
    .await;

    let append_payload = json!({"kind": "append-release-conflict"});
    let input = append_input(&run, "append-release-conflict", &append_payload);

    let release_lock_tx = hold_release_lock(&pool, run.id).await;

    let mut append_tx = pool.begin().await.expect("begin append tx");
    let error = append_workflow_steps_tx(&mut append_tx, &input)
        .await
        .expect_err("exclusive release lock should make append conflict");
    assert_eq!(query_error_code(&error), Some("workflow.release_conflict"));
    append_tx
        .commit()
        .await
        .expect("commit after conflict should not persist partial append");
    release_lock_tx
        .rollback()
        .await
        .expect("release exclusive workflow release lock");

    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    assert!(
        steps
            .iter()
            .all(|step| step.step_key.as_str() != "appended")
    );

    let mutation_count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM workflow_run_mutations
         WHERE workflow_run_id = $1
           AND mutation_key = $2",
    )
    .bind(run.id)
    .bind("append-release-conflict")
    .fetch_one(&pool)
    .await
    .expect("count append mutation rows");
    assert_eq!(mutation_count, 0);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn append_workflow_steps_idempotency_uses_jsonb_numeric_equality() {
    let (pool, database) = setup_ephemeral_pool("workflow_append_numeric_retry", 8).await;

    let run = enqueue_gate(
        &pool,
        "workflow.test.append_numeric_retry",
        "append-numeric-gate",
    )
    .await;

    let first_payload: Value = serde_json::from_str(
        r#"{"amount": 1.0, "items": [{"quantity": 2.0}], "fraction": 0.10, "scientific": 1e2, "negative_zero": -0}"#,
    )
    .expect("parse first numeric payload");
    let retry_payload = json!({
        "amount": 1,
        "items": [{"quantity": 2}],
        "fraction": 0.1,
        "scientific": 100,
        "negative_zero": 0,
    });

    append_workflow_steps(&pool, &append_input(&run, "append-numeric", &first_payload))
        .await
        .expect("first append succeeds");

    let retry = append_workflow_steps(&pool, &append_input(&run, "append-numeric", &retry_payload))
        .await
        .expect("numeric-equivalent append retry returns existing mutation");
    assert_eq!(retry.outcome, AppendWorkflowStepsOutcome::AlreadyApplied);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn append_workflow_steps_identical_retry_after_closed_window_is_already_applied() {
    let (pool, database) = setup_ephemeral_pool("workflow_append_retry_closed_window", 8).await;

    let run = enqueue_gate(
        &pool,
        "workflow.test.append_retry_closed_window",
        "append-closed-window-gate",
    )
    .await;

    let append_payload = json!({"kind": "append-after-closed-window"});
    let input = append_input(&run, "append-closed-window", &append_payload);

    let first = append_workflow_steps(&pool, &input)
        .await
        .expect("first append succeeds");
    assert_eq!(first.outcome, AppendWorkflowStepsOutcome::Appended);

    let completed_gate = complete_external_workflow_step(&pool, &gate_success(run.id))
        .await
        .expect("complete append window external step");
    assert_eq!(completed_gate.status, WorkflowStepStatus::Succeeded);

    let retry = append_workflow_steps(&pool, &input)
        .await
        .expect("identical append retry after closed window returns existing mutation");
    assert_eq!(retry.outcome, AppendWorkflowStepsOutcome::AlreadyApplied);
    assert_eq!(retry.appended_steps.len(), 1);
    assert_eq!(retry.appended_steps[0].id, first.appended_steps[0].id);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_survives_appended_steps() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_after_append", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_after_append");
    let payload = json!({"kind": "append"});
    let metadata = json!({"source": "test"});
    let workflow = gated_workflow(workflow_type, &metadata, &payload)
        .idempotency_key("same-workflow-after-append")
        .try_build()
        .expect("build workflow");

    let first = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let appended_payload = json!({"kind": "appended"});
    append_workflow_steps(&pool, &append_input(&first, "append-1", &appended_payload))
        .await
        .expect("append workflow step");

    let second = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("idempotent retry after append returns existing run");
    assert_eq!(first.id, second.id);

    teardown_ephemeral_pool(pool, database).await;
}
