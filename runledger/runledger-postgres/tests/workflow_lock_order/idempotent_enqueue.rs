use super::*;
use runledger_core::jobs::WorkflowRunEnqueue;
use runledger_postgres::DbTx;
use runledger_postgres::jobs::{
    AppendWorkflowStepsInput, append_workflow_steps_tx, enqueue_workflow_run_tx,
};
use serde_json::Value;

const KIND: JobType<'static> = JobType::new("jobs.test.idempotent_enqueue_lock");

fn workflow<'a>(payload: &'a Value, organization_id: Option<Uuid>) -> WorkflowRunEnqueue<'a> {
    let mut builder = WorkflowRunEnqueueBuilder::new(
        WorkflowType::new("workflow.test.idempotent_enqueue_lock"),
        payload,
    )
    .idempotency_key("shared");
    if let Some(organization_id) = organization_id {
        builder = builder.organization_id(organization_id);
    }
    builder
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

async fn append_open(
    tx: &mut DbTx<'_>,
    run_id: Uuid,
    organization_id: Option<Uuid>,
    key: &'static str,
) -> Result<(), Error> {
    let payload = json!({});
    append_workflow_steps_tx(
        tx,
        &AppendWorkflowStepsInput {
            workflow_run_id: run_id,
            scope: WorkflowRunMutationScope::exact(organization_id),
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
    Ok(())
}

async fn append(
    mut tx: DbTx<'static>,
    run_id: Uuid,
    organization_id: Option<Uuid>,
    key: &'static str,
) -> Result<(), Error> {
    append_open(&mut tx, run_id, organization_id, key).await?;
    tx.commit().await.expect("commit append");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_idempotent_enqueue_then_append_transactions_both_commit() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_append", 6).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    for organization_id in [None, Some(Uuid::now_v7())] {
        let run_id = enqueue_workflow_run(&pool, &workflow(&payload, organization_id))
            .await
            .expect("first enqueue")
            .id;

        let mut first = pool.begin().await.expect("begin first");
        let mut second = pool.begin().await.expect("begin second");
        for tx in [&mut first, &mut second] {
            let existing = tokio::time::timeout(
                Duration::from_secs(3),
                enqueue_workflow_run_tx(tx, &workflow(&payload, organization_id)),
            )
            .await
            .expect("a duplicate enqueue must not wait for another open duplicate")
            .expect("duplicate enqueue");
            assert_eq!(existing.id, run_id);
        }
        let tasks = [("first", first), ("second", second)]
            .map(|(key, tx)| tokio::spawn(append(tx, run_id, organization_id, key)));
        for task in tasks {
            let result = task.await.expect("append task joins");
            assert_not_deadlocked(&result, "append after idempotent enqueue");
            result.expect("append after idempotent enqueue");
        }
    }
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn open_duplicate_enqueue_does_not_delay_job_completion() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_completion", 4).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    for organization_id in [None, Some(Uuid::now_v7())] {
        enqueue_workflow_run(&pool, &workflow(&payload, organization_id))
            .await
            .expect("first enqueue");
        let job = claim_jobs_for_types(&pool, "duplicate-worker", 30, 1, &[KIND])
            .await
            .expect("claim")
            .pop()
            .expect("claimed job");
        let mut duplicate = pool.begin().await.expect("begin duplicate");
        enqueue_workflow_run_tx(&mut duplicate, &workflow(&payload, organization_id))
            .await
            .expect("duplicate enqueue");
        tokio::time::timeout(Duration::from_secs(3), spawn_job_success(&pool, job))
            .await
            .expect("completion must not wait for the duplicate enqueue")
            .expect("completion task joins")
            .expect("completion succeeds");
        duplicate.commit().await.expect("commit duplicate");
    }
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn duplicate_enqueue_does_not_wait_on_open_append() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_open_append", 4).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    for organization_id in [None, Some(Uuid::now_v7())] {
        let run_id = enqueue_workflow_run(&pool, &workflow(&payload, organization_id))
            .await
            .expect("first enqueue")
            .id;
        let mut holder = pool.begin().await.expect("begin holder");
        append_open(&mut holder, run_id, organization_id, "open-append")
            .await
            .expect("open append updates workflow run");

        let mut duplicate = pool.begin().await.expect("begin duplicate");
        let existing = tokio::time::timeout(
            Duration::from_secs(3),
            enqueue_workflow_run_tx(&mut duplicate, &workflow(&payload, organization_id)),
        )
        .await
        .expect("duplicate enqueue must not wait for an open run update")
        .expect("duplicate enqueue");
        assert_eq!(existing.id, run_id);

        duplicate.commit().await.expect("commit duplicate");
        holder.commit().await.expect("commit holder");
    }
    teardown_ephemeral_pool(pool, database).await;
}
