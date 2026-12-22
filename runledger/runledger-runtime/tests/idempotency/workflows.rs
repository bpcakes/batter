use super::*;
use runledger_postgres::jobs::WorkflowRunMutationScope;

#[tokio::test]
async fn workflow_idempotency_lookup_keeps_global_and_org_scopes_separate() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_scope", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_scope");
    let payload = json!({"kind": "scope"});
    let metadata = json!({"source": "test"});
    let org_id = Uuid::now_v7();

    let org_workflow = gated_workflow(workflow_type, &metadata, &payload)
        .organization_id(org_id)
        .idempotency_key("same-key")
        .try_build()
        .expect("build org workflow");
    let org_run = enqueue_workflow_run(&pool, &org_workflow)
        .await
        .expect("enqueue org workflow");

    assert!(
        get_workflow_run_by_type_and_idempotency_key(&pool, None, workflow_type, "same-key")
            .await
            .expect("global lookup succeeds")
            .is_none(),
        "global lookup must not return an org-scoped run"
    );

    let global_workflow = gated_workflow(workflow_type, &metadata, &payload)
        .idempotency_key("same-key")
        .try_build()
        .expect("build global workflow");
    let global_run = enqueue_workflow_run(&pool, &global_workflow)
        .await
        .expect("enqueue global workflow");

    let loaded_global =
        get_workflow_run_by_type_and_idempotency_key(&pool, None, workflow_type, "same-key")
            .await
            .expect("load global workflow")
            .expect("global workflow exists");
    let loaded_org = get_workflow_run_by_type_and_idempotency_key(
        &pool,
        Some(org_id),
        workflow_type,
        "same-key",
    )
    .await
    .expect("load org workflow")
    .expect("org workflow exists");

    assert_eq!(loaded_global.id, global_run.id);
    assert_eq!(loaded_org.id, org_run.id);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_returns_existing_run_for_identical_retry() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_retry", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_retry");
    let payload = json!({"kind": "retry"});
    let metadata = json!({"source": "test"});
    let workflow = gated_workflow(workflow_type, &metadata, &payload)
        .idempotency_key("same-workflow")
        .try_build()
        .expect("build workflow");

    let first = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let second = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("idempotent workflow retry returns existing run");

    assert_eq!(first.id, second.id);
    let steps = list_workflow_steps(&pool, None, first.id)
        .await
        .expect("list workflow steps");
    assert_eq!(steps.len(), 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn org_scoped_workflow_enqueue_idempotency_returns_existing_run() {
    let (pool, database) = setup_ephemeral_pool("workflow_org_idempotent_retry", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.org_idempotent_retry");
    let payload = json!({"kind": "org-retry"});
    let metadata = json!({"source": "test"});
    let org_id = Uuid::now_v7();
    let workflow = gated_workflow(workflow_type, &metadata, &payload)
        .organization_id(org_id)
        .idempotency_key("same-org-workflow")
        .try_build()
        .expect("build org workflow");

    let first = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("first org workflow enqueue succeeds");
    let second = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("org-scoped workflow retry returns existing run");

    assert_eq!(first.id, second.id);
    assert_eq!(second.organization_id, Some(org_id));
    let steps = list_workflow_steps(&pool, Some(org_id), first.id)
        .await
        .expect("list org workflow steps");
    assert_eq!(steps.len(), 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_uses_jsonb_numeric_equality() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_numeric_retry", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_numeric_retry");
    let first_payload = json!({"kind": "numeric", "amount": 1.0});
    let retry_payload = json!({"kind": "numeric", "amount": 1});
    let first_metadata = json!({"source": "test", "batch": 1.0});
    let retry_metadata = json!({"source": "test", "batch": 1});
    let first_workflow = gated_workflow(workflow_type, &first_metadata, &first_payload)
        .idempotency_key("same-workflow-numeric")
        .try_build()
        .expect("build first workflow");
    let retry_workflow = gated_workflow(workflow_type, &retry_metadata, &retry_payload)
        .idempotency_key("same-workflow-numeric")
        .try_build()
        .expect("build retry workflow");

    let first = enqueue_workflow_run(&pool, &first_workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let retry = enqueue_workflow_run(&pool, &retry_workflow)
        .await
        .expect("numeric-equivalent workflow retry returns existing run");

    assert_eq!(first.id, retry.id);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn legacy_workflow_enqueue_idempotency_snapshot_missing_is_rejected() {
    let (pool, database) = setup_ephemeral_pool("legacy_workflow_idempotent_rejected", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.legacy_idempotent_rejected");
    let payload = json!({"kind": "legacy-snapshot-missing"});
    let metadata = json!({"source": "test"});
    let first_workflow = gated_workflow(workflow_type, &metadata, &payload)
        .idempotency_key("legacy-same-workflow-missing-snapshot")
        .try_build()
        .expect("build first workflow");
    let retry_workflow = gated_workflow(workflow_type, &metadata, &payload)
        .idempotency_key("legacy-same-workflow-missing-snapshot")
        .try_build()
        .expect("build retry workflow");

    let first = enqueue_workflow_run(&pool, &first_workflow)
        .await
        .expect("first workflow enqueue succeeds");
    drop_workflow_idempotency_cutover_constraint(&pool).await;
    sqlx::query("UPDATE workflow_runs SET enqueue_request = NULL WHERE id = $1")
        .bind(first.id)
        .execute(&pool)
        .await
        .expect("simulate legacy workflow row");

    let error = enqueue_workflow_run(&pool, &retry_workflow)
        .await
        .expect_err("legacy workflow retry without enqueue_request should be rejected");

    assert_eq!(
        query_error_code(&error),
        Some("workflow.legacy_idempotency_snapshot_missing")
    );
    teardown_ephemeral_pool(pool, database).await;
}

async fn drop_workflow_idempotency_cutover_constraint(pool: &sqlx::PgPool) {
    sqlx::query(
        "ALTER TABLE workflow_runs DROP CONSTRAINT ck_workflow_runs_idempotency_enqueue_request",
    )
    .execute(pool)
    .await
    .expect("drop workflow_runs idempotency cutover constraint");
}

#[tokio::test]
async fn idempotent_workflow_enqueue_tx_rejects_non_read_committed_transaction() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_isolation", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_isolation");
    let payload = json!({"kind": "isolation"});
    let metadata = json!({"source": "test"});
    let workflow = gated_workflow(workflow_type, &metadata, &payload)
        .idempotency_key("same-workflow-isolation")
        .try_build()
        .expect("build workflow");

    let mut tx = repeatable_read(&pool).await;
    let error = enqueue_workflow_run_tx(&mut tx, &workflow)
        .await
        .expect_err("keyed workflow enqueue should reject non-read-committed isolation");
    assert_eq!(
        query_error_code(&error),
        Some("workflow.enqueue_idempotency_unsupported_isolation")
    );
    tx.rollback().await.expect("rollback repeatable read tx");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_treats_cleared_job_stage_as_queued() {
    let (pool, database) = setup_ephemeral_pool("workflow_default_stage_retry", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.default_stage_retry");
    let job_type = JobType::new("jobs.test.workflow_default_stage_retry");
    register_job_definition(&pool, job_type).await;

    let payload = json!({"kind": "default-stage"});
    let metadata = json!({"source": "test"});
    let first_step = WorkflowStepEnqueueBuilder::new(StepKey::new("root"), job_type, &payload)
        .clear_stage()
        .try_build()
        .expect("build job step with cleared stage");
    let first_workflow = WorkflowRunEnqueueBuilder::new(workflow_type, &metadata)
        .idempotency_key("same-workflow-default-stage")
        .step(first_step)
        .try_build()
        .expect("build first workflow");

    let retry_step = WorkflowStepEnqueueBuilder::new(StepKey::new("root"), job_type, &payload)
        .try_build()
        .expect("build job step with default queued stage");
    let retry_workflow = WorkflowRunEnqueueBuilder::new(workflow_type, &metadata)
        .idempotency_key("same-workflow-default-stage")
        .step(retry_step)
        .try_build()
        .expect("build retry workflow");

    let first = enqueue_workflow_run(&pool, &first_workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let retry = enqueue_workflow_run(&pool, &retry_workflow)
        .await
        .expect("retry with default queued stage returns existing run");

    assert_eq!(first.id, retry.id);
    let steps = list_workflow_steps(&pool, None, first.id)
        .await
        .expect("list workflow steps");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].stage, Some(JobStage::Queued));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_matches_reordered_steps_and_dependencies() {
    let (pool, database) = setup_ephemeral_pool("workflow_reordered_enqueue", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.reordered_enqueue");
    let payload = json!({"kind": "reordered"});
    let metadata = json!({"source": "test"});
    let root = external_step("root", &payload);
    let alpha = WorkflowStepEnqueueBuilder::new_external(StepKey::new("alpha"), &payload)
        .depends_on_success(&[StepKey::new("root")])
        .try_build()
        .expect("build alpha external step");
    let beta = WorkflowStepEnqueueBuilder::new_external(StepKey::new("beta"), &payload)
        .depends_on_success(&[StepKey::new("root"), StepKey::new("alpha")])
        .try_build()
        .expect("build beta external step");
    let workflow = WorkflowRunEnqueueBuilder::new(workflow_type, &metadata)
        .idempotency_key("same-workflow-reordered")
        .step(root.clone())
        .step(alpha.clone())
        .step(beta.clone())
        .try_build()
        .expect("build first workflow");

    let reordered_beta = WorkflowStepEnqueueBuilder::new_external(StepKey::new("beta"), &payload)
        .depends_on_success(&[StepKey::new("alpha"), StepKey::new("root")])
        .try_build()
        .expect("build reordered beta external step");
    let reordered = WorkflowRunEnqueueBuilder::new(workflow_type, &metadata)
        .idempotency_key("same-workflow-reordered")
        .step(reordered_beta)
        .step(alpha)
        .step(root)
        .try_build()
        .expect("build reordered workflow");

    let first = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let retry = enqueue_workflow_run(&pool, &reordered)
        .await
        .expect("reordered workflow retry returns existing run");

    assert_eq!(first.id, retry.id);
    let steps = list_workflow_steps(&pool, None, first.id)
        .await
        .expect("list workflow steps");
    assert_eq!(steps.len(), 3);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_without_idempotency_always_inserts_new_run() {
    let (pool, database) = setup_ephemeral_pool("workflow_unkeyed_enqueue", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.unkeyed_enqueue");
    let payload = json!({"kind": "unkeyed"});
    let metadata = json!({"source": "test"});
    let workflow = gated_workflow(workflow_type, &metadata, &payload)
        .try_build()
        .expect("build workflow");

    let first = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let second = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("unkeyed workflow enqueue creates a new run");

    assert_ne!(first.id, second.id);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_rejects_conflicting_retry() {
    let (pool, database) = setup_ephemeral_pool("workflow_idempotent_conflict", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_conflict");
    let first_payload = json!({"kind": "first"});
    let changed_payload = json!({"kind": "changed"});
    let metadata = json!({"source": "test"});
    let first = gated_workflow(workflow_type, &metadata, &first_payload)
        .idempotency_key("conflicting-workflow")
        .try_build()
        .expect("build first workflow");
    let changed = gated_workflow(workflow_type, &metadata, &changed_payload)
        .idempotency_key("conflicting-workflow")
        .try_build()
        .expect("build changed workflow");

    enqueue_workflow_run(&pool, &first)
        .await
        .expect("first workflow enqueue succeeds");
    let error = enqueue_workflow_run(&pool, &changed)
        .await
        .expect_err("conflicting workflow retry should be rejected");

    assert_eq!(
        query_error_code(&error),
        Some("workflow.enqueue_conflicting_retry")
    );
    assert_error_does_not_expose(&error, "conflicting-workflow");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_rejects_changed_result_step_key() {
    let (pool, database) =
        setup_ephemeral_pool("workflow_idempotent_result_step_conflict", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_result_step_conflict");
    let metadata = json!({"source": "test"});
    let first_payload = json!({"step": "first"});
    let second_payload = json!({"step": "second"});
    let with_result = |key| {
        WorkflowRunEnqueueBuilder::new(workflow_type, &metadata)
            .idempotency_key("conflicting-workflow-result-step")
            .step(external_step("first", &first_payload))
            .step(external_step("second", &second_payload))
            .try_result_step_key(key)
            .expect("set result step")
            .try_build()
            .expect("build workflow")
    };
    let first = with_result("first");
    let changed = with_result("second");

    enqueue_workflow_run(&pool, &first)
        .await
        .expect("first workflow enqueue succeeds");
    let error = enqueue_workflow_run(&pool, &changed)
        .await
        .expect_err("changed result step retry should be rejected");

    assert_eq!(
        query_error_code(&error),
        Some("workflow.enqueue_conflicting_retry")
    );
    assert_error_does_not_expose(&error, "conflicting-workflow-result-step");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_enqueue_idempotency_survives_pending_step_payload_mutation() {
    let (pool, database) =
        setup_ephemeral_pool("workflow_idempotent_after_payload_mutation", 8).await;

    let workflow_type = WorkflowType::new("workflow.test.idempotent_after_payload_mutation");
    let job_type = JobType::new("jobs.test.workflow_payload_mutation");
    register_job_definition(&pool, job_type).await;

    let original_payload = json!({"kind": "original"});
    let changed_payload = json!({"kind": "changed"});
    let metadata = json!({"source": "test"});
    let step = WorkflowStepEnqueueBuilder::new(StepKey::new("root"), job_type, &original_payload)
        .try_build()
        .expect("build job step");
    let workflow = WorkflowRunEnqueueBuilder::new(workflow_type, &metadata)
        .idempotency_key("same-workflow-after-payload-mutation")
        .step(step)
        .try_build()
        .expect("build workflow");

    let first = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("first workflow enqueue succeeds");
    let step = list_workflow_steps(&pool, None, first.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .next()
        .expect("workflow step exists");
    let job_id = step.job_id.expect("root job should be enqueued");
    let mut tx = pool.begin().await.expect("begin payload update tx");
    let updated = update_workflow_step_and_pending_job_payload_tx(
        &mut tx,
        first.id,
        WorkflowRunMutationScope::Global,
        step.id,
        job_id,
        &changed_payload,
    )
    .await
    .expect("update pending workflow step payload");
    assert!(updated);
    tx.commit().await.expect("commit payload update tx");

    let second = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("idempotent retry after payload mutation returns existing run");
    assert_eq!(first.id, second.id);

    teardown_ephemeral_pool(pool, database).await;
}
