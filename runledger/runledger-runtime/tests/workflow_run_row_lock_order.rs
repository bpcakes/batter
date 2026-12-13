use runledger_core::jobs::WorkflowStepStatus;
use runledger_postgres::jobs::{complete_external_workflow_step_tx, list_workflow_steps};
use runledger_test_support::teardown_ephemeral_pool;
use support::{gate_success, query_error_code};

mod support;
#[path = "support/workflow_locks.rs"]
mod workflow_locks;
use workflow_locks::{await_spawned_task, setup_case, spawn_cancel, wait_for_lock_activity};

#[tokio::test]
async fn external_completion_conflicts_when_cancel_waits_on_the_run_row() {
    let (pool, database, case) = setup_case("external_cancel_run_row", 8).await;
    let run_id = case
        .enqueue(&pool, [case.gate(), case.job_after("dependent", "gate")])
        .await
        .id;

    let mut external_tx = pool.begin().await.expect("begin external tx");
    sqlx::query("SELECT 1 FROM workflow_runs WHERE id = $1 FOR UPDATE")
        .bind(run_id)
        .execute(&mut *external_tx)
        .await
        .expect("hold workflow run row for external completion");
    sqlx::query("SELECT id FROM workflow_steps WHERE workflow_run_id = $1 ORDER BY id FOR UPDATE")
        .bind(run_id)
        .execute(&mut *external_tx)
        .await
        .expect("hold workflow step rows for external completion");

    let mut cancel_task = spawn_cancel(&pool, run_id);

    wait_for_lock_activity(&pool, "lock_workflow_run_row", 100).await;

    let error = complete_external_workflow_step_tx(&mut external_tx, &gate_success(run_id))
        .await
        .expect_err("cancel-owned release lock should make external completion conflict");
    assert_eq!(query_error_code(&error), Some("workflow.release_conflict"));
    external_tx
        .rollback()
        .await
        .expect("rollback external completion");

    await_spawned_task(
        &mut cancel_task,
        "cancel should finish after external rollback",
    )
    .await
    .expect("cancel workflow run should succeed");

    let steps = list_workflow_steps(&pool, None, run_id)
        .await
        .expect("list workflow steps");
    let step = |key: &str| {
        steps
            .iter()
            .find(|step| step.step_key.as_str() == key)
            .expect("workflow step exists")
    };
    assert_eq!(step("gate").status, WorkflowStepStatus::Canceled);
    assert_eq!(step("dependent").status, WorkflowStepStatus::Canceled);
    assert!(step("dependent").job_id.is_none());

    teardown_ephemeral_pool(pool, database).await;
}
