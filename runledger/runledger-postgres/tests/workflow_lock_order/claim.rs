use super::*;
use runledger_core::jobs::JobStatus;
use runledger_postgres::jobs::{AppendWorkflowStepsInput, append_workflow_steps_tx, claim_jobs};
use sqlx::postgres::PgPoolOptions;

const KIND: JobType<'static> = JobType::new("jobs.test.claim_held_run");
const KEYED_A: JobType<'static> = JobType::new("jobs.test.claim_keyed_deadlock_a");
const KEYED_B: JobType<'static> = JobType::new("jobs.test.claim_keyed_deadlock_b");

async fn step_job_id(pool: &DbPool, run_id: Uuid, key: &str) -> Uuid {
    list_workflow_steps(pool, None, run_id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .find(|step| step.step_key.as_str() == key)
        .and_then(|step| step.job_id)
        .expect("step job id")
}

async fn install_resource_insert_gate(pool: &DbPool, job_id: Uuid, gate_key: i64) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION test_gate_resource_claim_insert() RETURNS trigger LANGUAGE plpgsql AS $body$
         BEGIN
             IF NEW.job_id = '{job_id}'::uuid THEN
                 PERFORM pg_advisory_xact_lock({gate_key});
             END IF;
             RETURN NEW;
         END $body$;
         CREATE TRIGGER test_gate_resource_claim_insert
         BEFORE INSERT ON job_execution_resource_claims
         FOR EACH ROW EXECUTE FUNCTION test_gate_resource_claim_insert();"
    )))
    .execute(pool)
    .await
    .expect("install resource insert gate");
}

#[tokio::test]
async fn claim_passes_over_every_due_job_of_a_held_run_and_leaves_them_claimable() {
    let (pool, database) = setup_ephemeral_pool("workflow_claim_held_run", 4).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    let mut held =
        WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test.claim_held_run"), &payload)
            .step(
                WorkflowStepEnqueueBuilder::new_external(StepKey::new("window"), &payload)
                    .try_build()
                    .expect("window step"),
            );
    for key in ["a", "b", "c"] {
        held = held.step(
            WorkflowStepEnqueueBuilder::new(StepKey::new(key), KIND, &payload)
                .execution_resource(key)
                .try_build()
                .expect("keyed job step"),
        );
    }
    held = held.step(
        WorkflowStepEnqueueBuilder::new(StepKey::new("unkeyed"), KIND, &payload)
            .try_build()
            .expect("unkeyed job step"),
    );
    let held_run_id = enqueue_workflow_run(&pool, &held.try_build().expect("held workflow"))
        .await
        .expect("enqueue held workflow")
        .id;
    let other_run_id = enqueue_workflow_run(
        &pool,
        &WorkflowRunEnqueueBuilder::new(
            WorkflowType::new("workflow.test.claim_unheld_run"),
            &payload,
        )
        .step(
            WorkflowStepEnqueueBuilder::new(StepKey::new("other"), KIND, &payload)
                .try_build()
                .expect("unheld step"),
        )
        .try_build()
        .expect("unheld workflow"),
    )
    .await
    .expect("enqueue unheld workflow")
    .id;
    let other_job = step_job_id(&pool, other_run_id, "other").await;
    let direct = support::enqueue_test_job(&pool, KIND.as_str(), None, &payload).await;

    let mut holder = pool.begin().await.expect("begin holder");
    append_workflow_steps_tx(
        &mut holder,
        &AppendWorkflowStepsInput {
            workflow_run_id: held_run_id,
            scope: WorkflowRunMutationScope::Global,
            mutation_key: "hold-run",
            mutation_metadata: &payload,
            append_window_step_key: StepKey::new("window"),
            steps: vec![
                WorkflowStepEnqueueBuilder::new(StepKey::new("later"), KIND, &payload)
                    .try_build()
                    .expect("appended step"),
            ],
        },
    )
    .await
    .expect("open append holds the run");
    let claimed = tokio::time::timeout(
        Duration::from_secs(3),
        claim_jobs(&pool, "claim-worker", 30, 2),
    )
    .await
    .expect("claim must not wait for a held run")
    .expect("claim beside the held run");
    let mut claimed_ids = claimed.iter().map(|job| job.id).collect::<Vec<_>>();
    claimed_ids.sort();
    let mut expected_ids = vec![other_job, direct];
    expected_ids.sort();
    assert_eq!(claimed_ids, expected_ids);

    holder.rollback().await.expect("release the run");
    let rest = claim_jobs(&pool, "claim-worker", 30, 5)
        .await
        .expect("claim the released run");
    assert_eq!(
        rest.iter().map(|job| job.attempt).collect::<Vec<_>>(),
        [1, 1, 1, 1]
    );
    teardown_ephemeral_pool(pool, database).await;
}

async fn hold_advisory_gate(pool: &DbPool, gate_key: i64) -> (runledger_postgres::DbTx<'_>, i32) {
    let mut gate = pool.begin().await.expect("begin gate");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate pid");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(gate_key)
        .execute(&mut *gate)
        .await
        .expect("hold gate");
    (gate, gate_pid)
}

async fn single_conn_pool(url: &str) -> (DbPool, i32) {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .expect("single-connection pool");
    let pid = reaper::backend(&pool).await;
    (pool, pid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keyed_claim_does_not_deadlock_with_completion_and_append() {
    const GATE: i64 = 991_383;
    let (pool, database) = setup_ephemeral_pool("workflow_claim_keyed_deadlock", 8).await;
    register_test_job_definition(&pool, KEYED_A.as_str()).await;
    register_test_job_definition(&pool, KEYED_B.as_str()).await;
    let payload = json!({});
    let run_id = enqueue_workflow_run(
        &pool,
        &WorkflowRunEnqueueBuilder::new(
            WorkflowType::new("workflow.test.claim_keyed_deadlock"),
            &payload,
        )
        .step(
            WorkflowStepEnqueueBuilder::new_external(StepKey::new("window"), &payload)
                .try_build()
                .expect("window step"),
        )
        .step(
            WorkflowStepEnqueueBuilder::new(StepKey::new("a"), KEYED_A, &payload)
                .execution_resource("shared")
                .try_build()
                .expect("step a"),
        )
        .step(
            WorkflowStepEnqueueBuilder::new(StepKey::new("b"), KEYED_B, &payload)
                .execution_resource("shared")
                .try_build()
                .expect("step b"),
        )
        .try_build()
        .expect("workflow"),
    )
    .await
    .expect("enqueue workflow")
    .id;
    let job_b_id = step_job_id(&pool, run_id, "b").await;
    install_resource_insert_gate(&pool, job_b_id, GATE).await;

    let (gate, gate_pid) = hold_advisory_gate(&pool, GATE).await;
    let (claim_b_pool, claim_b_pid) = single_conn_pool(database.url()).await;
    let (append_pool, append_pid) = single_conn_pool(database.url()).await;
    let (complete_a_pool, complete_a_pid) = single_conn_pool(database.url()).await;

    let claim_b = tokio::spawn({
        let pool = claim_b_pool.clone();
        async move { claim_jobs_for_types(&pool, "worker-b", 30, 1, &[KEYED_B]).await }
    });
    let claim_b_gated = reaper::wait_blocked(&pool, claim_b_pid, gate_pid).await;

    let job_a = claim_jobs_for_types(&pool, "worker-a", 30, 1, &[KEYED_A])
        .await
        .expect("claim a")
        .pop()
        .expect("job a claimed");

    let mut append_tx = append_pool.begin().await.expect("begin append");
    let append_result = tokio::time::timeout(
        Duration::from_secs(3),
        append_workflow_steps_tx(
            &mut append_tx,
            &AppendWorkflowStepsInput {
                workflow_run_id: run_id,
                scope: WorkflowRunMutationScope::Global,
                mutation_key: "concurrent-append",
                mutation_metadata: &payload,
                append_window_step_key: StepKey::new("window"),
                steps: vec![
                    WorkflowStepEnqueueBuilder::new(StepKey::new("c"), KEYED_A, &payload)
                        .try_build()
                        .expect("step c"),
                ],
            },
        ),
    )
    .await;

    let complete_a = spawn_job_success(&complete_a_pool, job_a);
    let complete_a_blocked = if append_result.is_ok() {
        reaper::wait_blocked(&pool, complete_a_pid, append_pid).await
    } else {
        false
    };

    gate.rollback().await.expect("open resource insert gate");
    let claim_b_waited_on_completion = if complete_a_blocked {
        reaper::wait_blocked(&pool, claim_b_pid, complete_a_pid).await
    } else {
        false
    };
    append_tx.commit().await.expect("commit append");

    let complete_a_result = reaper::joined(complete_a).await;
    let claim_b_result = reaper::joined(claim_b).await;
    claim_b_pool.close().await;
    append_pool.close().await;
    complete_a_pool.close().await;

    assert!(claim_b_gated, "claim b must reach resource insert gate");
    append_result
        .expect("append must not block on claim b's workflow step lock")
        .expect("append succeeds");
    assert!(
        complete_a_blocked,
        "completion a must wait on open append after deleting resource claim"
    );
    assert!(
        claim_b_waited_on_completion,
        "claim b must reach resource conflict wait against completion a"
    );
    let complete_a_result = complete_a_result.expect("complete a joins");
    assert_not_deadlocked(&complete_a_result, "completion a");
    complete_a_result.expect("completion a succeeds");

    let claim_b_jobs = claim_b_result.expect("claim b joins");
    if let Err(Error::QueryError(error)) = &claim_b_jobs {
        assert_ne!(
            error.sqlstate(),
            Some(DEADLOCK_DETECTED),
            "claim b lost a deadlock: {}",
            error.internal_message()
        );
    }
    let claim_b_jobs = claim_b_jobs.expect("claim b succeeds");
    assert_eq!(claim_b_jobs.len(), 1);
    assert_eq!(claim_b_jobs[0].id, job_b_id);
    assert_eq!(claim_b_jobs[0].attempt, 1);

    let owner: (Uuid, i32) = sqlx::query_as(
        "SELECT job_id, attempt FROM job_execution_resource_claims WHERE resource_key = 'shared'",
    )
    .fetch_one(&pool)
    .await
    .expect("resource claim owner");
    assert_eq!(owner, (job_b_id, 1));
    assert_eq!(
        step_status(&pool, run_id, "a").await,
        WorkflowStepStatus::Succeeded
    );
    assert_eq!(
        step_status(&pool, run_id, "b").await,
        WorkflowStepStatus::Running
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keyed_claim_releases_resource_claim_when_step_locks_before_step_phase() {
    const GATE: i64 = 991_384;
    let (pool, database) = setup_ephemeral_pool("workflow_claim_keyed_cleanup", 6).await;
    register_test_job_definition(&pool, KIND.as_str()).await;
    let payload = json!({});
    let run_id = enqueue_workflow_run(
        &pool,
        &WorkflowRunEnqueueBuilder::new(
            WorkflowType::new("workflow.test.claim_keyed_cleanup"),
            &payload,
        )
        .step(
            WorkflowStepEnqueueBuilder::new(StepKey::new("keyed"), KIND, &payload)
                .execution_resource("cleanup-key")
                .try_build()
                .expect("keyed step"),
        )
        .try_build()
        .expect("workflow"),
    )
    .await
    .expect("enqueue workflow")
    .id;
    let keyed_job_id = step_job_id(&pool, run_id, "keyed").await;
    let direct = support::enqueue_test_job(&pool, KIND.as_str(), None, &payload).await;
    install_resource_insert_gate(&pool, keyed_job_id, GATE).await;

    let (gate, gate_pid) = hold_advisory_gate(&pool, GATE).await;
    let (claim_pool, claim_pid) = single_conn_pool(database.url()).await;
    let claim = tokio::spawn({
        let pool = claim_pool.clone();
        async move { claim_jobs(&pool, "cleanup-worker", 30, 2).await }
    });
    let gated = reaper::wait_blocked(&pool, claim_pid, gate_pid).await;

    let mut holder = pool.begin().await.expect("begin holder");
    sqlx::query("SELECT 1 FROM workflow_steps WHERE workflow_run_id = $1 FOR UPDATE")
        .bind(run_id)
        .execute(&mut *holder)
        .await
        .expect("lock workflow step after resource insert gate");

    gate.rollback().await.expect("release gate");
    let claimed = reaper::joined(claim).await;
    claim_pool.close().await;

    assert!(gated, "claim must reach resource insert gate");
    let claimed = claimed.expect("claim joins").expect("claim succeeds");
    assert_eq!(
        claimed.iter().map(|job| job.id).collect::<Vec<_>>(),
        [direct]
    );

    let remaining_claims: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM job_execution_resource_claims WHERE resource_key = 'cleanup-key'",
    )
    .fetch_one(&pool)
    .await
    .expect("count resource claims");
    assert_eq!(remaining_claims, 0);

    let (status, attempt): (String, i32) =
        sqlx::query_as("SELECT status::text, attempt FROM job_queue WHERE id = $1")
            .bind(keyed_job_id)
            .fetch_one(&pool)
            .await
            .expect("keyed job state");
    assert_eq!(status, JobStatus::Pending.as_db_value());
    assert_eq!(attempt, 0);

    holder.rollback().await.expect("release holder");
    let later = claim_jobs(&pool, "cleanup-worker", 30, 1)
        .await
        .expect("claim released keyed job");
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].id, keyed_job_id);
    assert_eq!(later[0].attempt, 1);
    teardown_ephemeral_pool(pool, database).await;
}
