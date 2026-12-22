use super::*;
use runledger_core::jobs::WorkflowRunEnqueue;
use runledger_postgres::DbTx;
use runledger_postgres::jobs::{
    AppendWorkflowStepsInput, append_workflow_steps_tx, enqueue_workflow_run_tx,
};
use serde_json::Value;

const KIND: JobType<'static> = JobType::new("jobs.test.idempotent_enqueue_lock");

fn workflow(payload: &Value) -> WorkflowRunEnqueue<'_> {
    WorkflowRunEnqueueBuilder::new(
        WorkflowType::new("workflow.test.idempotent_enqueue_lock"),
        payload,
    )
    .idempotency_key("shared")
    .step(
        WorkflowStepEnqueueBuilder::new_external(StepKey::new("window"), payload)
            .try_build()
            .expect("window step"),
    )
    .step(
        WorkflowStepEnqueueBuilder::new(StepKey::new("job"), KIND, payload)
            .try_build()
            .expect("job step"),
    )
    .try_build()
    .expect("workflow")
}

async fn append(mut tx: DbTx<'static>, run_id: Uuid, key: &'static str) -> Result<(), Error> {
    let payload = json!({});
    append_workflow_steps_tx(
        &mut tx,
        &AppendWorkflowStepsInput {
            workflow_run_id: run_id,
            scope: WorkflowRunMutationScope::Global,
            mutation_key: key,
            mutation_metadata: &payload,
            append_window_step_key: StepKey::new("window"),
            steps: vec![
                WorkflowStepEnqueueBuilder::new(StepKey::new(key), KIND, &payload)
                    .try_build()
                    .expect("appended step"),
            ],
        },
    )
    .await?;
    tx.commit().await.expect("commit append");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_idempotent_enqueue_then_append_transactions_both_commit() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_append", 6).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    let run_id = enqueue_workflow_run(&pool, &workflow(&payload))
        .await
        .expect("first enqueue")
        .id;

    let mut first = pool.begin().await.expect("begin first");
    let mut second = pool.begin().await.expect("begin second");
    for tx in [&mut first, &mut second] {
        let existing = tokio::time::timeout(
            Duration::from_secs(3),
            enqueue_workflow_run_tx(tx, &workflow(&payload)),
        )
        .await
        .expect("a duplicate enqueue must not wait for another open duplicate")
        .expect("duplicate enqueue");
        assert_eq!(existing.id, run_id);
    }
    let tasks = [("first", first), ("second", second)]
        .map(|(key, tx)| tokio::spawn(append(tx, run_id, key)));
    for task in tasks {
        let result = task.await.expect("append task joins");
        assert_not_deadlocked(&result, "append after idempotent enqueue");
        result.expect("append after idempotent enqueue");
    }
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn open_duplicate_enqueue_does_not_delay_job_completion() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_completion", 4).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    enqueue_workflow_run(&pool, &workflow(&payload))
        .await
        .expect("first enqueue");
    let job = claim_jobs_for_types(&pool, "duplicate-worker", 30, 1, &[KIND])
        .await
        .expect("claim")
        .pop()
        .expect("claimed job");
    let mut duplicate = pool.begin().await.expect("begin duplicate");
    enqueue_workflow_run_tx(&mut duplicate, &workflow(&payload))
        .await
        .expect("duplicate enqueue");
    tokio::time::timeout(Duration::from_secs(3), spawn_job_success(&pool, job))
        .await
        .expect("completion must not wait for the duplicate enqueue")
        .expect("completion task joins")
        .expect("completion succeeds");
    duplicate.commit().await.expect("commit duplicate");
    teardown_ephemeral_pool(pool, database).await;
}
