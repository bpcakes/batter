use super::*;
use runledger_postgres::jobs::claim_jobs;

const KIND: JobType<'static> = JobType::new("jobs.test.claim_held_run");

#[tokio::test]
async fn claim_passes_over_every_due_job_of_a_held_run_and_leaves_them_claimable() {
    let (pool, database) = setup_ephemeral_pool("workflow_claim_held_run", 3).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    let mut run =
        WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test.claim_held_run"), &payload);
    for key in ["a", "b", "c"] {
        run = run.step(
            WorkflowStepEnqueueBuilder::new(StepKey::new(key), KIND, &payload)
                .execution_resource(key)
                .try_build()
                .expect("job step"),
        );
    }
    enqueue_workflow_run(&pool, &run.try_build().expect("workflow"))
        .await
        .expect("enqueue workflow");
    let direct = support::enqueue_test_job(&pool, KIND.as_str(), None, &payload).await;

    let mut holder = pool.begin().await.expect("begin holder");
    sqlx::query("SELECT 1 FROM workflow_steps FOR UPDATE")
        .execute(&mut *holder)
        .await
        .expect("hold the run's steps");
    let claimed = tokio::time::timeout(
        Duration::from_secs(3),
        claim_jobs(&pool, "claim-worker", 30, 1),
    )
    .await
    .expect("claim must not wait for a held step")
    .expect("claim beside the held run");
    assert_eq!(
        claimed.iter().map(|job| job.id).collect::<Vec<_>>(),
        [direct]
    );

    holder.rollback().await.expect("release the run");
    let rest = claim_jobs(&pool, "claim-worker", 30, 4)
        .await
        .expect("claim the released run");
    assert_eq!(
        rest.iter().map(|job| job.attempt).collect::<Vec<_>>(),
        [1, 1, 1]
    );
    teardown_ephemeral_pool(pool, database).await;
}
