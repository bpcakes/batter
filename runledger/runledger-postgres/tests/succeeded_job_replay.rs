use runledger_core::jobs::{
    JobEventType, JobStage, JobStatus, JobType, StepKey, WorkflowRunEnqueueBuilder,
    WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::jobs::{
    CompareAndReplaySucceededJob, CompareAndReplaySucceededJobOutcome, DecodedJobEventPayload,
    JobCompletionUpdate, JobEnqueue, JobEnqueueDisposition, JobEnqueueOutcome,
    JobPayloadUuidArrayFieldUpdate, JobScope, claim_jobs, compare_and_replay_succeeded_job,
    compare_and_replay_succeeded_job_tx, complete_job_success_for_lease, enqueue_job,
    enqueue_job_with_execution_resource, enqueue_workflow_run, get_job_by_id, list_job_events,
    list_workflow_steps, update_job_payload_uuid_array_field,
};
use runledger_postgres::{DbPool, Error, QueryErrorCategory};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::{Row, types::Uuid};
use tokio::sync::Barrier;

use crate::support::{claim_one_job, claimed_lease, register_test_job_definition, test_job};

const JOB_TYPE: &str = "jobs.test.succeeded_replay";
const EXECUTION_RESOURCE: &str = "provider-account:successful-replay";

async fn enqueue_keyed_source(
    pool: &DbPool,
    organization_id: Uuid,
    payload: &Value,
    idempotency_key: &str,
) -> Uuid {
    enqueue_job(
        pool,
        &JobEnqueue {
            job_type: JobType::new(JOB_TYPE),
            organization_id: Some(organization_id),
            payload,
            priority: Some(77),
            max_attempts: Some(5),
            timeout_seconds: Some(123),
            next_run_at: None,
            idempotency_key: Some(idempotency_key),
            stage: Some(JobStage::Queued),
        },
    )
    .await
    .expect("enqueue keyed replay source")
}

async fn enqueue_with_resource(pool: &DbPool, organization_id: Uuid, operation: &str) -> Uuid {
    let payload = json!({"operation": operation});
    enqueue_job_with_execution_resource(
        pool,
        &JobEnqueue {
            organization_id: Some(organization_id),
            ..test_job(JobType::new(JOB_TYPE), &payload)
        },
        EXECUTION_RESOURCE,
    )
    .await
    .expect("enqueue job with execution resource")
    .job_id
}

async fn complete_source_with_result(
    pool: &DbPool,
    source_job_id: Uuid,
    checkpoint: &Value,
    output: &Value,
) {
    let claim = claim_one_job(pool, "worker-successful-replay-source").await;
    assert_eq!(claim.id, source_job_id);
    complete_job_success_for_lease(
        pool,
        claimed_lease(&claim),
        Some(&JobCompletionUpdate {
            progress_done: Some(8),
            progress_total: Some(8),
            checkpoint: Some(checkpoint),
            output: Some(output),
        }),
    )
    .await
    .expect("complete replay source");
}

async fn completed_source(pool: &DbPool, tenant: u128) -> (Uuid, Uuid) {
    register_test_job_definition(pool, JOB_TYPE).await;
    let organization_id = Uuid::from_u128(tenant);
    let source_job_id = enqueue_keyed_source(
        pool,
        organization_id,
        &json!({"customer_id": format!("customer-{tenant}")}),
        &format!("original-operation-{tenant}"),
    )
    .await;
    complete_source_with_result(
        pool,
        source_job_id,
        &json!({"cursor": 1}),
        &json!({"artifact_id": format!("artifact-{tenant}")}),
    )
    .await;
    (organization_id, source_job_id)
}

fn replay_request<'a>(
    scope: JobScope,
    source_job_id: Uuid,
    replay_request_key: &'a str,
    reason: &'a str,
) -> CompareAndReplaySucceededJob<'a> {
    CompareAndReplaySucceededJob {
        scope,
        source_job_id,
        expected_run_number: 1,
        replay_request_key,
        reason,
    }
}

fn assert_replayed(
    outcome: CompareAndReplaySucceededJobOutcome,
    expected_source: Uuid,
) -> JobEnqueueOutcome {
    let CompareAndReplaySucceededJobOutcome::Replayed {
        source_job_id,
        source_run_number,
        replay,
    } = outcome
    else {
        panic!("expected replay outcome, got {outcome:?}");
    };
    assert_eq!(source_job_id, expected_source);
    assert_eq!(source_run_number, 1);
    replay
}

async fn apply_replay(
    pool: &DbPool,
    request: &CompareAndReplaySucceededJob<'_>,
) -> JobEnqueueOutcome {
    let outcome = compare_and_replay_succeeded_job(pool, request.clone())
        .await
        .expect("replay successful source");
    assert_replayed(outcome, request.source_job_id)
}

async fn replay_count(pool: &DbPool, request: &CompareAndReplaySucceededJob<'_>) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM job_replays
         WHERE source_job_id = $1
           AND source_run_number = $2
           AND replay_request_key = $3",
    )
    .bind(request.source_job_id)
    .bind(request.expected_run_number)
    .bind(request.replay_request_key)
    .fetch_one(pool)
    .await
    .expect("count replay lineage")
}

fn assert_replay_conflict(error: Error) {
    let Error::QueryError(error) = error else {
        panic!("expected classified replay conflict, got {error:?}");
    };
    assert_eq!(error.category(), QueryErrorCategory::Conflict);
    assert_eq!(error.code(), "job.replay_idempotency_conflict");
}

async fn assert_source_preserved(
    pool: &DbPool,
    organization_id: Uuid,
    source_job_id: Uuid,
    checkpoint: &Value,
    output: &Value,
) {
    let source = get_job_by_id(pool, Some(organization_id), source_job_id)
        .await
        .expect("load successful source")
        .expect("source exists");
    assert_eq!(source.status, JobStatus::Succeeded);
    assert_eq!(source.run_number, 1);
    assert_eq!(source.progress_done, Some(8));
    assert_eq!(source.progress_total, Some(8));
    assert_eq!(source.checkpoint.as_ref(), Some(checkpoint));
    assert_eq!(source.output.as_ref(), Some(output));
    assert_eq!(
        source.idempotency_key.as_deref(),
        Some("original-operation-501")
    );
}

async fn assert_replay_payload_remains_mutable(
    pool: &DbPool,
    organization_id: Uuid,
    replay_job_id: Uuid,
) {
    let related_id = Uuid::from_u128(50_100);
    let payload_update = update_job_payload_uuid_array_field(
        pool,
        organization_id,
        replay_job_id,
        JobType::new(JOB_TYPE),
        "related_ids",
        &[related_id],
    )
    .await
    .expect("update fresh replay payload");
    assert_eq!(payload_update, JobPayloadUuidArrayFieldUpdate::Updated);
    let updated_replay = get_job_by_id(pool, Some(organization_id), replay_job_id)
        .await
        .expect("reload replay after payload update")
        .expect("replay exists after payload update");
    assert_eq!(
        updated_replay.payload.get("related_ids"),
        Some(&json!([related_id]))
    );
}

async fn assert_replay_is_fresh(
    pool: &DbPool,
    organization_id: Uuid,
    replay_job_id: Uuid,
    payload: &Value,
) {
    let replay = get_job_by_id(pool, Some(organization_id), replay_job_id)
        .await
        .expect("load replay job")
        .expect("replay exists");
    assert_eq!(replay.status, JobStatus::Pending);
    assert_eq!(replay.run_number, 1);
    assert_eq!(replay.attempt, 0);
    assert_eq!(replay.stage, JobStage::Queued);
    assert_eq!(&replay.payload, payload);
    assert_eq!(replay.priority, 77);
    assert_eq!(replay.max_attempts, 5);
    assert_eq!(replay.timeout_seconds, 123);
    assert!(replay.progress_done.is_none());
    assert!(replay.progress_total.is_none());
    assert!(replay.checkpoint.is_none());
    assert!(replay.output.is_none());
    assert!(replay.idempotency_key.is_none());
    assert_eq!(
        sqlx::query_scalar::<_, Option<Value>>(
            "SELECT enqueue_request FROM job_queue WHERE id = $1",
        )
        .bind(replay.id)
        .fetch_one(pool)
        .await
        .expect("load replay enqueue snapshot"),
        None,
        "fresh unkeyed replay must keep ordinary unkeyed snapshot semantics"
    );

    assert_replay_payload_remains_mutable(pool, organization_id, replay_job_id).await;
}

async fn assert_replay_event_and_lineage(
    pool: &DbPool,
    request: &CompareAndReplaySucceededJob<'_>,
    replay_job_id: Uuid,
) {
    let source_job_id = request.source_job_id;
    let events = list_job_events(
        pool,
        request.scope.organization_id(),
        replay_job_id,
        10,
        None,
    )
    .await
    .expect("list replay events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, JobEventType::Enqueued);
    assert_eq!(
        events[0].payload,
        json!({
            "job_type": JOB_TYPE,
            "replayed_from_job_id": source_job_id,
            "replayed_from_run_number": 1,
            "replay_request_key": request.replay_request_key,
            "reason": request.reason
        })
    );
    match events[0].decoded_payload() {
        DecodedJobEventPayload::SuccessfulReplayEnqueued(payload) => {
            assert_eq!(payload.replayed_from_job_id, source_job_id);
            assert_eq!(payload.replayed_from_run_number, 1);
            assert_eq!(payload.replay_request_key, request.replay_request_key);
            assert_eq!(payload.reason, request.reason);
        }
        payload => panic!("expected decoded successful-replay payload, got {payload:?}"),
    }

    let lineage = sqlx::query(
        "SELECT source_job_id, source_run_number, replay_request_key, reason
         FROM job_replays
         WHERE replay_job_id = $1",
    )
    .bind(replay_job_id)
    .fetch_one(pool)
    .await
    .expect("load replay lineage");
    assert_eq!(lineage.get::<Uuid, _>("source_job_id"), source_job_id);
    assert_eq!(lineage.get::<i32, _>("source_run_number"), 1);
    assert_eq!(
        lineage.get::<String, _>("replay_request_key"),
        request.replay_request_key
    );
    assert_eq!(lineage.get::<String, _>("reason"), request.reason);
}

#[tokio::test]
async fn successful_replay_preserves_source_and_idempotently_creates_fresh_job() {
    let (pool, database) = setup_ephemeral_pool("postgres_successful_job_replay", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;
    let organization_id = Uuid::from_u128(501);
    let payload = json!({"customer_id": "customer-501", "operation": "sync"});
    let checkpoint = json!({"cursor": 8});
    let output = json!({"artifact_id": "artifact-501"});
    let source_job_id =
        enqueue_keyed_source(&pool, organization_id, &payload, "original-operation-501").await;
    complete_source_with_result(&pool, source_job_id, &checkpoint, &output).await;

    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "operator-action-501",
        "operator requested a fresh execution",
    );
    let first_replay = apply_replay(&pool, &request).await;
    assert_eq!(first_replay.disposition, JobEnqueueDisposition::Inserted);
    assert_ne!(first_replay.job_id, source_job_id);
    assert_eq!(first_replay.status, JobStatus::Pending);
    assert_eq!(first_replay.run_number, 1);

    assert_source_preserved(&pool, organization_id, source_job_id, &checkpoint, &output).await;
    assert_replay_is_fresh(&pool, organization_id, first_replay.job_id, &payload).await;
    assert_replay_event_and_lineage(&pool, &request, first_replay.job_id).await;

    let repeated_replay = apply_replay(&pool, &request).await;
    assert_eq!(repeated_replay.job_id, first_replay.job_id);
    assert_eq!(repeated_replay.disposition, JobEnqueueDisposition::Existing);

    let conflict = compare_and_replay_succeeded_job(
        &pool,
        CompareAndReplaySucceededJob {
            reason: "changed reason under same replay key",
            ..request
        },
    )
    .await
    .expect_err("changed replay request must conflict");
    assert_replay_conflict(conflict);

    let original_retry =
        enqueue_keyed_source(&pool, organization_id, &payload, "original-operation-501").await;
    assert_eq!(original_retry, source_job_id);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn successful_replay_preserves_the_source_execution_resource() {
    let (pool, database) = setup_ephemeral_pool("postgres_resource_successful_replay", 6).await;
    register_test_job_definition(&pool, JOB_TYPE).await;
    let organization_id = Uuid::from_u128(502);
    let source_job_id = enqueue_with_resource(&pool, organization_id, "resource-source").await;
    complete_source_with_result(&pool, source_job_id, &json!({}), &json!({})).await;

    let owner_job_id = enqueue_with_resource(&pool, organization_id, "resource-owner").await;
    let owner = claim_one_job(&pool, "worker-successful-replay-resource-owner").await;
    assert_eq!(owner.id, owner_job_id);

    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "resource-replay",
        "replay with the original resource fence",
    );
    let replay = apply_replay(&pool, &request).await;
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT execution_resource_key FROM job_queue WHERE id = $1",
        )
        .bind(replay.job_id)
        .fetch_one(&pool)
        .await
        .expect("load replay resource key")
        .as_deref(),
        Some(EXECUTION_RESOURCE)
    );
    assert!(
        claim_jobs(&pool, "worker-blocked-resource-replay", 30, 1)
            .await
            .expect("attempt claim while resource is owned")
            .is_empty()
    );

    complete_job_success_for_lease(&pool, claimed_lease(&owner), None)
        .await
        .expect("complete current resource owner");
    let claimed_replay = claim_one_job(&pool, "worker-resource-replay").await;
    assert_eq!(claimed_replay.id, replay.job_id);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn replay_retention_preserves_idempotency_until_the_source_is_deleted() {
    let (pool, database) = setup_ephemeral_pool("postgres_successful_replay_retention", 4).await;
    let (organization_id, source_job_id) = completed_source(&pool, 505).await;
    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "retention-safe-replay",
        "retain replay idempotency",
    );
    let first_replay = apply_replay(&pool, &request).await;

    let replay_claim = claim_one_job(&pool, "worker-successful-replay-retention").await;
    assert_eq!(replay_claim.id, first_replay.job_id);
    complete_job_success_for_lease(&pool, claimed_lease(&replay_claim), None)
        .await
        .expect("complete replay before retention");

    let delete_error = sqlx::query("DELETE FROM job_queue WHERE id = $1")
        .bind(first_replay.job_id)
        .execute(&pool)
        .await
        .expect_err("replay-only retention must preserve the idempotency lineage");
    assert_eq!(
        delete_error
            .as_database_error()
            .and_then(|database_error| database_error.constraint()),
        Some("fk_job_replays_replay_job")
    );

    let repeated_replay = apply_replay(&pool, &request).await;
    assert_eq!(repeated_replay.job_id, first_replay.job_id);
    assert_eq!(repeated_replay.status, JobStatus::Succeeded);
    assert_eq!(repeated_replay.disposition, JobEnqueueDisposition::Existing);

    let deleted = sqlx::query("DELETE FROM job_queue WHERE id = ANY($1::uuid[])")
        .bind(vec![source_job_id, first_replay.job_id])
        .execute(&pool)
        .await
        .expect("bulk retention may delete the source and replay together");
    assert_eq!(deleted.rows_affected(), 2);
    assert_eq!(replay_count(&pool, &request).await, 0);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn transactional_replay_rolls_back_and_exact_observations_do_not_mutate() {
    let (pool, database) = setup_ephemeral_pool("postgres_successful_job_replay_tx", 4).await;
    let (organization_id, source_job_id) = completed_source(&pool, 502).await;

    for (scope, replay_request_key, reason) in [
        (
            JobScope::Global,
            "wrong-scope",
            "must not disclose another scope",
        ),
        (
            JobScope::Organization(Uuid::from_u128(9_502)),
            "wrong-tenant",
            "must not disclose another tenant",
        ),
    ] {
        let outcome = compare_and_replay_succeeded_job(
            &pool,
            replay_request(scope, source_job_id, replay_request_key, reason),
        )
        .await
        .expect("cross-scope request is a normal outcome");
        assert!(
            matches!(outcome, CompareAndReplaySucceededJobOutcome::NotFound),
            "{replay_request_key}: {outcome:?}"
        );
    }

    let stale = compare_and_replay_succeeded_job(
        &pool,
        CompareAndReplaySucceededJob {
            scope: JobScope::Organization(organization_id),
            source_job_id,
            expected_run_number: 99,
            replay_request_key: "stale-run",
            reason: "stale observation",
        },
    )
    .await
    .expect("stale run is a normal outcome");
    let CompareAndReplaySucceededJobOutcome::ExpectationMismatch { actual } = stale else {
        panic!("expected replay expectation mismatch");
    };
    assert_eq!(actual.status, JobStatus::Succeeded);
    assert_eq!(actual.run_number, 1);

    let mut incompatible_tx = pool.begin().await.expect("begin incompatible replay tx");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *incompatible_tx)
        .await
        .expect("set incompatible replay isolation");
    let isolation_error = compare_and_replay_succeeded_job_tx(
        &mut incompatible_tx,
        replay_request(
            JobScope::Organization(organization_id),
            source_job_id,
            "wrong-isolation-action",
            "prove replay isolation validation",
        ),
    )
    .await
    .expect_err("caller-owned replay must reject repeatable read");
    let Error::QueryError(isolation_error) = isolation_error else {
        panic!("expected replay isolation validation error");
    };
    assert_eq!(isolation_error.category(), QueryErrorCategory::Validation);
    assert_eq!(
        isolation_error.code(),
        "job.compare_and_replay_unsupported_isolation"
    );
    incompatible_tx
        .rollback()
        .await
        .expect("rollback incompatible replay transaction");

    let mut tx = pool.begin().await.expect("begin replay transaction");
    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "rolled-back-action",
        "prove caller-owned rollback",
    );
    let inserted = compare_and_replay_succeeded_job_tx(&mut tx, request.clone())
        .await
        .expect("create replay in caller transaction");
    let rolled_back_replay = assert_replayed(inserted, source_job_id);
    tx.rollback().await.expect("rollback replay transaction");
    assert!(
        get_job_by_id(&pool, Some(organization_id), rolled_back_replay.job_id)
            .await
            .expect("query rolled-back replay")
            .is_none()
    );

    let committed_replay = apply_replay(&pool, &request).await;
    assert_eq!(
        committed_replay.disposition,
        JobEnqueueDisposition::Inserted
    );
    assert_ne!(committed_replay.job_id, rolled_back_replay.job_id);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn idempotent_existing_replay_holds_its_status_and_run_lock_until_commit() {
    let (pool, database) = setup_ephemeral_pool("postgres_existing_replay_lock", 4).await;
    let (organization_id, source_job_id) = completed_source(&pool, 505).await;
    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "operator-action-505",
        "prove existing replay lock",
    );
    let inserted_replay = apply_replay(&pool, &request).await;
    assert_eq!(inserted_replay.disposition, JobEnqueueDisposition::Inserted);

    let mut tx = pool
        .begin()
        .await
        .expect("begin existing replay transaction");
    let existing = compare_and_replay_succeeded_job_tx(&mut tx, request)
        .await
        .expect("load existing replay under caller transaction");
    let existing_replay = assert_replayed(existing, source_job_id);
    assert_eq!(existing_replay.job_id, inserted_replay.job_id);
    assert_eq!(existing_replay.status, JobStatus::Pending);
    assert_eq!(existing_replay.run_number, 1);
    assert_eq!(existing_replay.disposition, JobEnqueueDisposition::Existing);

    let claims_while_locked = claim_jobs(&pool, "worker-existing-replay-lock", 30, 1)
        .await
        .expect("attempt claim while existing replay is locked");
    assert!(
        claims_while_locked.is_empty(),
        "worker claim must skip the replay while its returned status/run snapshot is locked"
    );

    tx.commit()
        .await
        .expect("commit existing replay transaction");

    let claims_after_commit = claim_jobs(&pool, "worker-existing-replay-lock", 30, 1)
        .await
        .expect("claim replay after existing transaction commits");
    assert_eq!(claims_after_commit.len(), 1);
    assert_eq!(claims_after_commit[0].id, existing_replay.job_id);
    assert_eq!(claims_after_commit[0].status, JobStatus::Leased);
    assert_eq!(claims_after_commit[0].run_number, 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn conflicting_replay_request_does_not_lock_the_existing_replay() {
    let (pool, database) = setup_ephemeral_pool("postgres_replay_conflict_no_lock", 4).await;
    let (organization_id, source_job_id) = completed_source(&pool, 506).await;
    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "operator-action-506",
        "original replay reason",
    );
    let inserted_replay = apply_replay(&pool, &request).await;

    let mut conflict_tx = pool.begin().await.expect("begin conflicting replay tx");
    let error = compare_and_replay_succeeded_job_tx(
        &mut conflict_tx,
        CompareAndReplaySucceededJob {
            reason: "changed replay reason",
            ..request
        },
    )
    .await
    .expect_err("changed reason under one replay key must conflict");
    assert_replay_conflict(error);

    let claims = claim_jobs(&pool, "worker-replay-conflict-no-lock", 30, 1)
        .await
        .expect("claim replay while conflict transaction remains open");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].id, inserted_replay.job_id);
    conflict_tx
        .rollback()
        .await
        .expect("rollback conflict transaction");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn workflow_managed_success_cannot_be_replayed_as_a_direct_job() {
    let (pool, database) = setup_ephemeral_pool("postgres_workflow_successful_replay", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;
    let payload = json!({"kind": "workflow-step"});
    let metadata = json!({"test": "workflow-successful-replay"});
    let step =
        WorkflowStepEnqueueBuilder::new(StepKey::new("source"), JobType::new(JOB_TYPE), &payload)
            .try_build()
            .expect("build workflow step");
    let workflow = WorkflowRunEnqueueBuilder::new(
        WorkflowType::new("workflow.test.successful-replay"),
        &metadata,
    )
    .step(step)
    .try_build()
    .expect("build workflow");
    let run = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("enqueue workflow");
    let source_job_id = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .next()
        .and_then(|step| step.job_id)
        .expect("workflow job was released");
    let claim = claim_one_job(&pool, "worker-workflow-successful-replay").await;
    assert_eq!(claim.id, source_job_id);
    complete_job_success_for_lease(&pool, claimed_lease(&claim), None)
        .await
        .expect("complete workflow step");

    let error = compare_and_replay_succeeded_job(
        &pool,
        replay_request(
            JobScope::Global,
            source_job_id,
            "workflow-replay",
            "must reject direct workflow step replay",
        ),
    )
    .await
    .expect_err("workflow-managed success must be rejected");
    let Error::QueryError(error) = error else {
        panic!("expected workflow replay validation error");
    };
    assert_eq!(error.code(), "job.workflow_requeue_not_supported");
    assert_eq!(
        error.client_message(),
        "Workflow-managed jobs cannot be requeued directly."
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_retries_resolve_to_one_replay_job() {
    use JobEnqueueDisposition::{Existing, Inserted};

    let (pool, database) = setup_ephemeral_pool("postgres_concurrent_successful_replay", 6).await;
    let (organization_id, source_job_id) = completed_source(&pool, 503).await;
    let request = replay_request(
        JobScope::Organization(organization_id),
        source_job_id,
        "concurrent-operator-action",
        "one action retried concurrently",
    );

    let barrier = std::sync::Arc::new(Barrier::new(2));
    let spawn_replay = || {
        let pool = pool.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        let request = request.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            apply_replay(&pool, &request).await
        })
    };
    let (first, second) =
        tokio::try_join!(spawn_replay(), spawn_replay()).expect("join concurrent replays");
    assert_eq!(first.job_id, second.job_id);
    let dispositions = (first.disposition, second.disposition);
    assert!(
        matches!(dispositions, (Inserted, Existing) | (Existing, Inserted)),
        "{dispositions:?}"
    );
    assert_eq!(replay_count(&pool, &request).await, 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn replay_request_identity_is_validated_before_source_lookup() {
    let (pool, database) = setup_ephemeral_pool("postgres_successful_replay_validation", 2).await;
    let missing_source_job_id = Uuid::from_u128(504);

    let oversized_key = "x".repeat(513);
    for (key, reason, expected_code) in [
        (" ", "operator action", "job.replay_request_key_blank"),
        ("operator-action", "\t", "job.replay_reason_blank"),
        (
            oversized_key.as_str(),
            "operator action",
            "job.replay_request_key_too_long",
        ),
    ] {
        let error = compare_and_replay_succeeded_job(
            &pool,
            replay_request(JobScope::Global, missing_source_job_id, key, reason),
        )
        .await
        .expect_err("invalid replay request must fail before lookup");
        let Error::QueryError(error) = error else {
            panic!("expected replay validation error");
        };
        assert_eq!(error.category(), QueryErrorCategory::Validation);
        assert_eq!(error.code(), expected_code);
    }

    let maximum_key = "x".repeat(512);
    let outcome = compare_and_replay_succeeded_job(
        &pool,
        replay_request(
            JobScope::Global,
            missing_source_job_id,
            &maximum_key,
            "operator action",
        ),
    )
    .await
    .expect("maximum-length replay key is valid");
    assert!(matches!(
        outcome,
        CompareAndReplaySucceededJobOutcome::NotFound
    ));

    teardown_ephemeral_pool(pool, database).await;
}
