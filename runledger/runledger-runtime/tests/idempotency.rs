use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use runledger_core::jobs::{
    JobStage, JobType, StepKey, WorkflowRunEnqueueBuilder, WorkflowStepEnqueueBuilder,
    WorkflowStepStatus, WorkflowType,
};
use runledger_postgres::jobs::{
    JobEnqueue, JobRunningUpdate, claim_jobs_for_types, complete_job_success, enqueue_job,
    enqueue_job_tx, enqueue_workflow_run, enqueue_workflow_run_tx,
    get_workflow_run_by_type_and_idempotency_key, list_job_events, list_workflow_steps,
    mark_job_running, update_workflow_step_and_pending_job_payload_tx,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::sync::Barrier;

use runledger_test_support::{
    assert_postgres_18, setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool,
    teardown_ephemeral_pool,
};
use support::{external_step, gate_success, query_error_code, register_job_definition};

#[path = "support/queued.rs"]
mod queued;
mod support;
use queued::queued_job;
#[path = "support/transactions.rs"]
mod transactions;
use transactions::{hold_release_lock, repeatable_read};

fn assert_error_does_not_expose(error: &runledger_postgres::Error, sensitive: &str) {
    assert_public_error_does_not_expose(error, sensitive);
    if let runledger_postgres::Error::QueryError(query_error) = error {
        assert!(
            !query_error.internal_message().contains(sensitive),
            "internal query error message exposed sensitive value"
        );
    }
}

fn assert_public_error_does_not_expose(error: &runledger_postgres::Error, sensitive: &str) {
    assert!(
        !error.to_string().contains(sensitive),
        "public error display exposed sensitive value"
    );
    assert!(
        !format!("{error:?}").contains(sensitive),
        "debug error output exposed sensitive value"
    );

    if let runledger_postgres::Error::QueryError(query_error) = error {
        assert!(
            !query_error.client_message().contains(sensitive),
            "client query error message exposed sensitive value"
        );
    }
}

async fn job_database(
    prefix: &str,
    name: &'static str,
) -> (
    sqlx::PgPool,
    runledger_test_support::EphemeralDatabase,
    JobType<'static>,
) {
    let (pool, database) = setup_ephemeral_pool(prefix, 8).await;
    let job_type = JobType::new(name);
    register_job_definition(&pool, job_type).await;
    (pool, database, job_type)
}

fn configured_job<'a>(job_type: JobType<'a>, payload: &'a Value, key: &'a str) -> JobEnqueue<'a> {
    JobEnqueue {
        priority: Some(42),
        max_attempts: Some(2),
        timeout_seconds: Some(30),
        idempotency_key: Some(key),
        ..queued_job(job_type, payload)
    }
}

async fn assert_job_idempotency_conflict<'a>(
    pool: &sqlx::PgPool,
    first: JobEnqueue<'a>,
    change: impl FnOnce(&mut JobEnqueue<'a>) + Send,
) {
    enqueue_job(pool, &first)
        .await
        .expect("first enqueue succeeds");
    let mut changed = first;
    change(&mut changed);
    let error = enqueue_job(pool, &changed)
        .await
        .expect_err("changed idempotent retry should be rejected");
    assert_eq!(query_error_code(&error), Some("job.idempotency_conflict"));
    assert_error_does_not_expose(&error, changed.idempotency_key.expect("idempotent retry"));
}

#[tokio::test]
async fn job_enqueue_idempotency_returns_existing_job_for_identical_retry() {
    let (pool, database, job_type) =
        job_database("idempotent_job_retry", "jobs.test.idempotent_retry").await;

    let payload = json!({"kind": "retry"});
    let enqueue = configured_job(job_type, &payload, "same-job");

    let first = enqueue_job(&pool, &enqueue)
        .await
        .expect("first enqueue succeeds");
    let second = enqueue_job(&pool, &enqueue)
        .await
        .expect("idempotent retry returns existing job");

    assert_eq!(first, second);
    let events = list_job_events(&pool, None, first, 10, None)
        .await
        .expect("list job events");
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].event_type,
        runledger_core::jobs::JobEventType::Enqueued
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn org_scoped_job_enqueue_idempotency_returns_existing_job() {
    let (pool, database, job_type) =
        job_database("org_idempotent_job_retry", "jobs.test.org_idempotent_retry").await;

    let payload = json!({"kind": "org-retry"});
    let enqueue = JobEnqueue {
        organization_id: Some(Uuid::now_v7()),
        ..configured_job(job_type, &payload, "same-org-job")
    };

    let first = enqueue_job(&pool, &enqueue)
        .await
        .expect("first org enqueue succeeds");
    let second = enqueue_job(&pool, &enqueue)
        .await
        .expect("org-scoped retry returns existing job");

    assert_eq!(first, second);
    let events = list_job_events(&pool, enqueue.organization_id, first, 10, None)
        .await
        .expect("list org job events");
    assert_eq!(events.len(), 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_keeps_global_and_org_scopes_separate() {
    let (pool, database, job_type) = job_database(
        "job_idempotent_scope_retry",
        "jobs.test.idempotent_scope_retry",
    )
    .await;

    let payload = json!({"kind": "scope-retry"});
    let organization_id = Uuid::now_v7();
    let global = configured_job(job_type, &payload, "same-scope-key");
    let org_scoped = JobEnqueue {
        organization_id: Some(organization_id),
        ..global.clone()
    };

    let global_id = enqueue_job(&pool, &global)
        .await
        .expect("first global enqueue succeeds");
    let org_job_id = enqueue_job(&pool, &org_scoped)
        .await
        .expect("first org-scoped enqueue succeeds");
    assert_ne!(global_id, org_job_id);

    let global_retry = enqueue_job(&pool, &global)
        .await
        .expect("global retry returns original global job");
    let org_retry = enqueue_job(&pool, &org_scoped)
        .await
        .expect("org-scoped retry returns original org-scoped job");

    assert_eq!(global_retry, global_id);
    assert_eq!(org_retry, org_job_id);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_returns_one_job_for_concurrent_identical_retry() {
    let (pool, database, job_type) = job_database(
        "idempotent_job_concurrent_retry",
        "jobs.test.idempotent_concurrent_retry",
    )
    .await;

    let barrier = Arc::new(Barrier::new(2));
    let enqueue_task = || {
        let pool = pool.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            let payload = json!({"kind": "concurrent-retry"});
            let enqueue = configured_job(job_type, &payload, "same-job-concurrent");

            barrier.wait().await;
            enqueue_job(&pool, &enqueue).await
        })
    };

    let first_task = enqueue_task();
    let second_task = enqueue_task();
    let first = first_task
        .await
        .expect("first concurrent enqueue task should not panic")
        .expect("first concurrent enqueue succeeds");
    let second = second_task
        .await
        .expect("second concurrent enqueue task should not panic")
        .expect("second concurrent enqueue succeeds");

    assert_eq!(first, second);
    let events = list_job_events(&pool, None, first, 10, None)
        .await
        .expect("list job events");
    assert_eq!(events.len(), 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_uses_jsonb_numeric_equality() {
    let (pool, database, job_type) = job_database(
        "idempotent_job_numeric_retry",
        "jobs.test.idempotent_numeric_retry",
    )
    .await;

    let first_payload = json!({"kind": "numeric", "amount": 1.0});
    let retry_payload = json!({"kind": "numeric", "amount": 1});
    let first = configured_job(job_type, &first_payload, "same-job-numeric");
    let retry = JobEnqueue {
        payload: &retry_payload,
        ..first.clone()
    };

    let first_id = enqueue_job(&pool, &first)
        .await
        .expect("first enqueue succeeds");
    let retry_id = enqueue_job(&pool, &retry)
        .await
        .expect("numeric-equivalent retry returns existing job");

    assert_eq!(first_id, retry_id);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_normalizes_next_run_at_to_postgres_precision() {
    let (pool, database, job_type) = job_database(
        "idempotent_job_timestamp_precision",
        "jobs.test.idempotent_timestamp_precision",
    )
    .await;

    let payload = json!({"kind": "timestamp-precision"});
    let next_run_at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.123456789Z")
        .expect("parse first timestamp")
        .with_timezone(&Utc);
    let retry_next_run_at = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.123456999Z")
        .expect("parse retry timestamp")
        .with_timezone(&Utc);
    let enqueue = JobEnqueue {
        next_run_at: Some(next_run_at),
        idempotency_key: Some("same-job-timestamp-precision"),
        ..queued_job(job_type, &payload)
    };
    let retry = JobEnqueue {
        next_run_at: Some(retry_next_run_at),
        ..enqueue.clone()
    };

    let first = enqueue_job(&pool, &enqueue)
        .await
        .expect("first enqueue succeeds");
    let second = enqueue_job(&pool, &retry)
        .await
        .expect("same microsecond retry returns existing job");

    assert_eq!(first, second);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn legacy_job_enqueue_idempotency_snapshot_missing_is_rejected() {
    let (pool, database, job_type) = job_database(
        "legacy_idempotent_job_rejected",
        "jobs.test.legacy_idempotent_rejected",
    )
    .await;

    let first_payload = json!({"kind": "legacy-snapshot-missing"});
    let first = configured_job(job_type, &first_payload, "legacy-same-job-missing-snapshot");
    let retry = first.clone();

    let first_id = enqueue_job(&pool, &first)
        .await
        .expect("first enqueue succeeds");
    drop_job_idempotency_cutover_constraint(&pool).await;
    sqlx::query("UPDATE job_queue SET enqueue_request = NULL WHERE id = $1")
        .bind(first_id)
        .execute(&pool)
        .await
        .expect("simulate legacy job row");

    let error = enqueue_job(&pool, &retry)
        .await
        .expect_err("legacy retry without enqueue_request should be rejected");

    assert_eq!(
        query_error_code(&error),
        Some("job.legacy_idempotency_snapshot_missing")
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn idempotent_job_enqueue_tx_rejects_non_read_committed_transaction() {
    let (pool, database, job_type) =
        job_database("idempotent_job_isolation", "jobs.test.idempotent_isolation").await;

    let payload = json!({"kind": "isolation"});
    let enqueue = JobEnqueue {
        idempotency_key: Some("same-job-isolation"),
        ..queued_job(job_type, &payload)
    };

    let mut tx = repeatable_read(&pool).await;
    let error = enqueue_job_tx(&mut tx, &enqueue)
        .await
        .expect_err("keyed job enqueue should reject non-read-committed isolation");
    assert_eq!(
        query_error_code(&error),
        Some("job.enqueue_idempotency_unsupported_isolation")
    );
    tx.rollback().await.expect("rollback repeatable read tx");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn idempotent_job_enqueue_tx_accepts_read_uncommitted_transaction() {
    let (pool, database, job_type) = job_database(
        "idempotent_job_read_uncommitted",
        "jobs.test.idempotent_read_uncommitted",
    )
    .await;

    let payload = json!({"kind": "read-uncommitted"});
    let enqueue = JobEnqueue {
        idempotency_key: Some("same-job-read-uncommitted"),
        ..queued_job(job_type, &payload)
    };

    let mut tx = pool.begin().await.expect("begin read uncommitted tx");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED")
        .execute(&mut *tx)
        .await
        .expect("set read uncommitted isolation");
    let id = enqueue_job_tx(&mut tx, &enqueue)
        .await
        .expect("postgres read uncommitted behaves as read committed");
    assert_ne!(id, Uuid::nil());
    tx.rollback().await.expect("rollback read uncommitted tx");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_without_idempotency_always_inserts_new_job() {
    let (pool, database, job_type) =
        job_database("unkeyed_job_enqueue", "jobs.test.unkeyed_enqueue").await;

    let payload = json!({"kind": "unkeyed"});
    let enqueue = queued_job(job_type, &payload);

    let first = enqueue_job(&pool, &enqueue)
        .await
        .expect("first enqueue succeeds");
    let second = enqueue_job(&pool, &enqueue)
        .await
        .expect("unkeyed retry inserts a new job");

    assert_ne!(first, second);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_rejects_conflicting_retry() {
    let (pool, database, job_type) =
        job_database("idempotent_job_conflict", "jobs.test.idempotent_conflict").await;

    let first_payload = json!({"kind": "first"});
    let changed_payload = json!({"kind": "changed"});
    let first = JobEnqueue {
        idempotency_key: Some("conflicting-job"),
        ..queued_job(job_type, &first_payload)
    };
    assert_job_idempotency_conflict(&pool, first, |retry| retry.payload = &changed_payload).await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_rejects_changed_request_fields() {
    let (pool, database, job_type) = job_database(
        "idempotent_job_request_fields",
        "jobs.test.idempotent_request_fields",
    )
    .await;

    let payload = json!({"kind": "request-fields"});
    let next_run_at = Utc::now() + Duration::minutes(10);

    let scheduled_job = |key| JobEnqueue {
        next_run_at: Some(next_run_at),
        stage: Some(JobStage::Scheduled),
        ..configured_job(job_type, &payload, key)
    };
    assert_job_idempotency_conflict(&pool, scheduled_job("changed-priority"), |retry| {
        retry.priority = Some(43);
    })
    .await;
    assert_job_idempotency_conflict(&pool, scheduled_job("changed-max-attempts"), |retry| {
        retry.max_attempts = Some(3);
    })
    .await;
    assert_job_idempotency_conflict(&pool, scheduled_job("changed-timeout"), |retry| {
        retry.timeout_seconds = Some(31);
    })
    .await;
    assert_job_idempotency_conflict(&pool, scheduled_job("changed-next-run"), |retry| {
        retry.next_run_at = Some(next_run_at + Duration::seconds(1));
    })
    .await;
    assert_job_idempotency_conflict(&pool, scheduled_job("changed-stage"), |retry| {
        retry.stage = Some(JobStage::Queued);
    })
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_enqueue_idempotency_survives_lifecycle_stage_mutation() {
    let (pool, database, job_type) = job_database(
        "idempotent_job_stage_mutation",
        "jobs.test.idempotent_stage_mutation",
    )
    .await;

    let payload = json!({"kind": "stage-mutation"});
    let enqueue = configured_job(job_type, &payload, "same-job-after-stage-change");

    let job_id = enqueue_job(&pool, &enqueue)
        .await
        .expect("first enqueue succeeds");
    let mut claimed = claim_jobs_for_types(&pool, "worker-stage-mutation", 30, 1, &[job_type])
        .await
        .expect("claim job");
    let claim = claimed.pop().expect("job should be claimable");
    mark_job_running(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        claim
            .worker_id
            .as_deref()
            .expect("claimed job has worker id"),
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect("mark job running");

    let after_running = enqueue_job(&pool, &enqueue)
        .await
        .expect("retry after running stage returns existing job");
    assert_eq!(after_running, job_id);

    complete_job_success(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        claim
            .worker_id
            .as_deref()
            .expect("claimed job has worker id"),
        None,
    )
    .await
    .expect("complete job");

    let after_success = enqueue_job(&pool, &enqueue)
        .await
        .expect("retry after completed stage returns existing job");
    assert_eq!(after_success, job_id);

    teardown_ephemeral_pool(pool, database).await;
}

fn gated_workflow<'a>(
    workflow_type: WorkflowType<'a>,
    metadata: &'a Value,
    payload: &'a Value,
) -> WorkflowRunEnqueueBuilder<'a> {
    WorkflowRunEnqueueBuilder::new(workflow_type, metadata).step(external_step("gate", payload))
}

async fn drop_job_idempotency_cutover_constraint(pool: &sqlx::PgPool) {
    sqlx::query("ALTER TABLE job_queue DROP CONSTRAINT ck_job_queue_idempotency_enqueue_request")
        .execute(pool)
        .await
        .expect("drop job_queue idempotency cutover constraint");
}

#[path = "idempotency/append.rs"]
mod append;
#[path = "idempotency/workflows.rs"]
mod workflows;
