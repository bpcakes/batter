use super::*;

fn spawn_success(
    pool: &sqlx::PgPool,
    job: &JobQueueRecord,
) -> JoinHandle<runledger_postgres::Result<()>> {
    let pool = pool.clone();
    let (id, run_number, attempt) = (job.id, job.run_number, job.attempt);
    let worker = job.worker_id.clone().expect("claimed job has worker id");
    tokio::spawn(async move {
        complete_job_success(&pool, id, run_number, attempt, &worker, None).await
    })
}

#[tokio::test]
async fn workflow_step_release_proceeds_while_another_release_holds_shared_lock() {
    let (pool, database, case) = setup_case("release_shared_lock", 8).await;
    let run = case
        .enqueue(&pool, [case.gate(), case.job_after("dependent", "gate")])
        .await;

    let mut shared_release_tx = pool.begin().await.expect("begin shared release tx");
    sqlx::query!(
        "SELECT pg_advisory_xact_lock_shared($1)",
        workflow_run_release_lock_key(run.id)
    )
    .execute(&mut *shared_release_tx)
    .await
    .expect("hold shared workflow release advisory lock");

    let mut tx = pool.begin().await.expect("begin external completion tx");
    complete_external_workflow_step_tx(&mut tx, &gate_success(run.id))
        .await
        .expect("complete external gate");
    tx.commit().await.expect("commit external completion tx");
    shared_release_tx
        .rollback()
        .await
        .expect("release shared workflow release advisory lock");

    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    let dependent_step = steps
        .into_iter()
        .find(|step| step.step_key.as_str() == "dependent")
        .expect("dependent step exists");
    assert_eq!(dependent_step.status, WorkflowStepStatus::Enqueued);
    assert!(dependent_step.job_id.is_some());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_completion_waits_for_release_lock_and_releases_after_rollback() {
    let (pool, database, case) = setup_case("terminal_release_conflict", 8).await;
    let run = case.enqueue_through_gate(&pool).await;

    let parent_job = case.claim(&pool, "worker-terminal-conflict").await;

    let cancel_release_lock_tx = hold_release_lock(&pool, run.id).await;

    let mut completion_task = spawn_success(&pool, &parent_job);

    wait_for_lock_activity(&pool, "lock_workflow_run_release_shared", 90).await;

    cancel_release_lock_tx
        .rollback()
        .await
        .expect("release exclusive workflow release lock");
    await_spawned_task(
        &mut completion_task,
        "completion should finish after release lock rollback",
    )
    .await
    .expect("job completion should succeed after release lock rollback");

    let completed_parent = get_job_by_id(&pool, None, parent_job.id)
        .await
        .expect("load parent job")
        .expect("parent job exists");
    assert_eq!(completed_parent.status, JobStatus::Succeeded);

    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    let parent_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "parent")
        .expect("parent step exists");
    let child_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "child")
        .expect("child step exists");
    assert_eq!(parent_step.status, WorkflowStepStatus::Succeeded);
    assert_eq!(child_step.status, WorkflowStepStatus::Enqueued);
    assert!(child_step.job_id.is_some());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_completion_release_lock_timeout_returns_release_conflict() {
    let (pool, database, case) = setup_case("terminal_release_lock_timeout", 2).await;
    let run = case
        .enqueue(&pool, [case.root(), case.job_after("dependent", "root")])
        .await;

    let root_job = case.claim(&pool, "worker-timeout").await;
    let worker_id = root_job
        .worker_id
        .clone()
        .expect("claimed job has worker id");

    let cancel_lock_tx = hold_release_lock(&pool, run.id).await;

    let error = timeout(
        Duration::from_secs(15),
        complete_job_success(
            &pool,
            root_job.id,
            root_job.run_number,
            root_job.attempt,
            &worker_id,
            None,
        ),
    )
    .await
    .expect("completion should return after release lock timeout")
    .expect_err("release lock timeout should return a release conflict");
    assert_eq!(query_error_code(&error), Some("workflow.release_conflict"));
    let runledger_postgres::Error::QueryError(query_error) = &error else {
        panic!("expected query error");
    };
    assert_eq!(query_error.sqlstate(), Some("55P03"));
    assert!(query_error.source_arc().is_some());
    assert!(
        query_error
            .internal_message()
            .contains("timed out acquiring shared release advisory lock"),
        "{}",
        query_error.internal_message()
    );

    let lock_timeout: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
        .fetch_one(&pool)
        .await
        .expect("read returned completion connection lock_timeout");
    assert_eq!(lock_timeout, "0");

    cancel_lock_tx
        .rollback()
        .await
        .expect("release exclusive workflow release lock");
    let persisted = get_job_by_id(&pool, None, root_job.id)
        .await
        .expect("load root job")
        .expect("root job exists");
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.worker_id.as_deref(), Some(worker_id.as_str()));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_completion_release_conflict_can_be_committed_without_partial_mutation() {
    let (pool, database, case) = setup_case("external_release_conflict_commit", 8).await;
    let run = case
        .enqueue(&pool, [case.gate(), case.job_after("dependent", "gate")])
        .await;
    let release_lock_tx = hold_release_lock(&pool, run.id).await;

    let mut external_tx = pool.begin().await.expect("begin external tx");
    let error = complete_external_workflow_step_tx(&mut external_tx, &gate_success(run.id))
        .await
        .expect_err("exclusive release lock should make external completion conflict");
    assert_eq!(query_error_code(&error), Some("workflow.release_conflict"));
    external_tx
        .commit()
        .await
        .expect("commit after conflict should not persist partial mutation");
    release_lock_tx
        .rollback()
        .await
        .expect("release exclusive workflow release lock");

    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    let gate_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "gate")
        .expect("gate step exists");
    let dependent_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "dependent")
        .expect("dependent step exists");
    assert_eq!(gate_step.status, WorkflowStepStatus::WaitingForExternal);
    assert_eq!(dependent_step.status, WorkflowStepStatus::Blocked);
    assert!(dependent_step.job_id.is_none());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_completion_after_cancel_commit_does_not_reenqueue_dependents() {
    let (pool, database, case) = setup_case("terminal_release_cancel_commit", 8).await;
    let run = case.enqueue_through_gate(&pool).await;

    let parent_job = case.claim(&pool, "worker-cancel-commit").await;

    let mut cancel_release_lock_tx = hold_release_lock(&pool, run.id).await;

    let mut completion_task = spawn_success(&pool, &parent_job);

    wait_for_lock_activity(&pool, "lock_workflow_run_release_shared", 90).await;

    sqlx::query(
        "UPDATE workflow_runs
         SET status = 'CANCELED',
             finished_at = COALESCE(finished_at, now()),
             updated_at = now()
         WHERE id = $1",
    )
    .bind(run.id)
    .execute(&mut *cancel_release_lock_tx)
    .await
    .expect("mark workflow canceled while completion waits");
    sqlx::query(
        "UPDATE workflow_steps
         SET status = 'CANCELED',
             finished_at = COALESCE(finished_at, now()),
             updated_at = now()
         WHERE workflow_run_id = $1
           AND step_key = 'child'
           AND status = 'BLOCKED'",
    )
    .bind(run.id)
    .execute(&mut *cancel_release_lock_tx)
    .await
    .expect("mark dependent canceled while completion waits");
    cancel_release_lock_tx
        .commit()
        .await
        .expect("commit simulated cancel lock transaction");

    await_spawned_task(
        &mut completion_task,
        "completion should finish after cancel commit",
    )
    .await
    .expect("job completion should succeed after cancel commit");

    let run_status: String = sqlx::query_scalar(
        "SELECT status::text
         FROM workflow_runs
         WHERE id = $1",
    )
    .bind(run.id)
    .fetch_one(&pool)
    .await
    .expect("load workflow run status");
    assert_eq!(run_status, "CANCELED");

    let completed_parent = get_job_by_id(&pool, None, parent_job.id)
        .await
        .expect("load parent job")
        .expect("parent job exists");
    assert_eq!(completed_parent.status, JobStatus::Succeeded);

    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps");
    let parent_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "parent")
        .expect("parent step exists");
    let child_step = steps
        .iter()
        .find(|step| step.step_key.as_str() == "child")
        .expect("child step exists");
    assert_eq!(parent_step.status, WorkflowStepStatus::Succeeded);
    assert_eq!(child_step.status, WorkflowStepStatus::Canceled);
    assert!(child_step.job_id.is_none());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn external_completion_waits_for_ordered_step_locks_before_locking_gate() {
    let (pool, database) = setup_ephemeral_pool("workflow_external_lock_order", 8).await;

    let job_type = JobType::new("jobs.test.workflow_external_lock_order");
    register_job_definition(&pool, job_type).await;

    let run_id = Uuid::now_v7();
    let dependent_id =
        Uuid::parse_str("00000000-0000-0000-0000-000000000001").expect("valid dependent uuid");
    let gate_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").expect("valid gate uuid");

    sqlx::query(
        "INSERT INTO workflow_runs (
            id,
            workflow_type,
            status,
            metadata,
            started_at
         )
         VALUES ($1, 'workflow.test.external_lock_order', 'WAITING_FOR_EXTERNAL', '{}'::jsonb, now())",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .expect("insert workflow run");

    sqlx::query(
        "INSERT INTO workflow_steps (
            id,
            workflow_run_id,
            step_key,
            execution_kind,
            job_type,
            payload,
            priority,
            max_attempts,
            timeout_seconds,
            stage,
            status,
            dependency_count_total,
            dependency_count_pending,
            dependency_count_unsatisfied
         )
         VALUES
            ($1, $3, 'dependent', 'JOB', $4, '{}'::jsonb, 100, 3, 60, 'queued', 'BLOCKED', 1, 1, 0),
            ($2, $3, 'gate', 'EXTERNAL', NULL, '{}'::jsonb, NULL, NULL, NULL, NULL, 'WAITING_FOR_EXTERNAL', 0, 0, 0)",
    )
    .bind(dependent_id)
    .bind(gate_id)
    .bind(run_id)
    .bind(job_type.as_str())
    .execute(&pool)
    .await
    .expect("insert workflow steps");

    sqlx::query(
        "INSERT INTO workflow_step_dependencies (
            workflow_run_id,
            prerequisite_step_id,
            dependent_step_id,
            release_mode
         )
         VALUES ($1, $2, $3, 'ON_SUCCESS')",
    )
    .bind(run_id)
    .bind(gate_id)
    .bind(dependent_id)
    .execute(&pool)
    .await
    .expect("insert workflow dependency");

    let held_dependent_tx = hold_step(&pool, dependent_id).await;

    let completion_pool = pool.clone();
    let mut completion_task = tokio::spawn(async move {
        let mut tx = completion_pool.begin().await.expect("begin completion tx");
        let result = complete_external_workflow_step_tx(&mut tx, &gate_success(run_id)).await;
        if result.is_ok() {
            tx.commit().await.expect("commit completion tx");
        } else {
            tx.rollback().await.expect("rollback completion tx");
        }
        result.map(|_| ())
    });

    wait_for_lock_activity(&pool, "lock_workflow_step_rows_for_update", 100).await;

    assert_step_unlocked(
        &pool,
        gate_id,
        "external completion must not lock the gate before earlier step rows",
    )
    .await;

    held_dependent_tx
        .rollback()
        .await
        .expect("release dependent lock");
    await_spawned_task(
        &mut completion_task,
        "completion should finish after dependent lock release",
    )
    .await
    .expect("external completion should succeed");

    let steps = list_workflow_steps(&pool, None, run_id)
        .await
        .expect("list workflow steps");
    let dependent_step = steps
        .into_iter()
        .find(|step| step.step_key.as_str() == "dependent")
        .expect("dependent step exists");
    assert_eq!(dependent_step.status, WorkflowStepStatus::Enqueued);
    assert!(dependent_step.job_id.is_some());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn queue_success_waits_for_release_lock_and_releases_dependents() {
    let (pool, database, case) = setup_case("release_cancel_rollback", 8).await;
    let run = case
        .enqueue(&pool, [case.root(), case.job_after("dependent", "root")])
        .await;

    let root_job = case.claim(&pool, "worker-root").await;

    let cancel_lock_tx = hold_release_lock(&pool, run.id).await;

    let mut completion_task = spawn_success(&pool, &root_job);

    wait_for_lock_activity(&pool, "lock_workflow_run_release_shared", 90).await;

    cancel_lock_tx
        .rollback()
        .await
        .expect("rollback cancel lock transaction");
    await_spawned_task(
        &mut completion_task,
        "completion should finish after release lock rollback",
    )
    .await
    .expect("completion should commit terminal state after release lock rollback");

    let persisted_root = get_job_by_id(&pool, None, root_job.id)
        .await
        .expect("load root job")
        .expect("root job exists");
    assert_eq!(persisted_root.status, JobStatus::Succeeded);

    let released_steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps after release");
    let root_after_completion = released_steps
        .iter()
        .find(|step| step.step_key.as_str() == "root")
        .expect("root step exists after completion");
    assert_eq!(root_after_completion.status, WorkflowStepStatus::Succeeded);
    let dependent_after_completion = released_steps
        .iter()
        .find(|step| step.step_key.as_str() == "dependent")
        .expect("dependent step exists after release");
    assert_eq!(
        dependent_after_completion.status,
        WorkflowStepStatus::Enqueued
    );
    assert!(dependent_after_completion.job_id.is_some());

    teardown_ephemeral_pool(pool, database).await;
}
