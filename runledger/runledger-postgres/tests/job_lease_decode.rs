use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobFailureKind, JobStatus, JobType};
use runledger_postgres::jobs::{
    CanceledJobLease, CompareAndReplaySucceededJob, CompareAndRequeueJob, JobEnqueue,
    JobFailureUpdate, JobLeaseIdentity, JobLeaseState, JobListFilter, JobRequeueStatePolicy,
    JobScope, RequeueableJobStatus, cancel_job, claim_prestart_jobs,
    compare_and_replay_succeeded_job, compare_and_requeue_job, complete_job_failure,
    complete_job_success, enqueue_job_with_execution_resource, get_job_by_id, list_jobs,
    reap_expired_leases_with_diagnostics, release_unstarted_job_claim,
    update_job_payload_uuid_array_field,
};
use runledger_postgres::{DbPool, Error, JobLeaseDecodeError, QueryErrorCategory};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;
use sqlx::types::Uuid;

mod support;

use support::{claim_one_job, enqueue_test_job, register_test_job_definition};

const JOB_TYPE: &str = "jobs.test.lease_decode";
const SECRET_MARKER: &str = "secret-lease-decode-sentinel";

fn assert_lease_decode_error(error: Error, expected: JobLeaseDecodeError) {
    let Error::QueryError(query_error) = error else {
        panic!("expected query decode error, got {error:?}");
    };
    assert_eq!(query_error.category(), QueryErrorCategory::Internal);
    assert_eq!(query_error.code(), "job.invalid_persisted_lease_state");
    assert_eq!(query_error.lease_decode_error(), Some(expected));

    let display = query_error.to_string();
    let debug = format!("{query_error:?}");
    assert!(
        !display.contains(SECRET_MARKER),
        "Display must not leak secret payload or worker id: {display}"
    );
    assert!(
        !debug.contains(SECRET_MARKER),
        "Debug must not leak secret payload or worker id: {debug}"
    );
}

async fn run_update(pool: &DbPool, sql: &'static str, job_id: Uuid) {
    sqlx::query(sql)
        .bind(job_id)
        .execute(pool)
        .await
        .expect("apply test corruption update");
}

async fn delete_job_row(pool: &sqlx::PgPool, job_id: Uuid) {
    sqlx::query("DELETE FROM job_queue WHERE id = $1")
        .bind(job_id)
        .execute(pool)
        .await
        .expect("clean up corrupt row");
}

async fn assert_pending_contradictions(pool: &sqlx::PgPool, payload: &serde_json::Value) {
    let pending_cases: [(&str, JobLeaseDecodeError); 6] = [
        (
            "UPDATE job_queue SET worker_id = 'secret-lease-decode-sentinel' WHERE id = $1",
            JobLeaseDecodeError::PendingHasLeaseOwner,
        ),
        (
            "UPDATE job_queue SET lease_expires_at = now() WHERE id = $1",
            JobLeaseDecodeError::PendingHasLeaseExpiry,
        ),
        (
            "UPDATE job_queue SET last_heartbeat_at = now() WHERE id = $1",
            JobLeaseDecodeError::PendingHasHeartbeat,
        ),
        (
            "UPDATE job_queue SET finished_at = now() WHERE id = $1",
            JobLeaseDecodeError::PendingHasFinishedAt,
        ),
        (
            "UPDATE job_queue SET started_at = now() WHERE id = $1",
            JobLeaseDecodeError::UnattemptedRowHasStartedAt {
                status: JobStatus::Pending,
            },
        ),
        (
            "UPDATE job_queue SET attempt = 1, started_at = NULL WHERE id = $1",
            JobLeaseDecodeError::AttemptedRowMissingStartedAt {
                status: JobStatus::Pending,
            },
        ),
    ];

    for (sql, expected) in pending_cases {
        let job_id = enqueue_test_job(pool, JOB_TYPE, None, payload).await;
        run_update(pool, sql, job_id).await;
        assert_lease_decode_error(
            get_job_by_id(pool, None, job_id)
                .await
                .expect_err("get_job_by_id must reject contradictory PENDING row"),
            expected,
        );
        assert_lease_decode_error(
            list_jobs(
                pool,
                &JobListFilter {
                    organization_id: None,
                    status: Some(JobStatus::Pending),
                    job_type: Some(JOB_TYPE),
                    limit: 50,
                    offset: 0,
                },
            )
            .await
            .expect_err("list_jobs must reject contradictory PENDING row"),
            expected,
        );
        delete_job_row(pool, job_id).await;
    }
}

async fn assert_leased_contradictions(pool: &sqlx::PgPool, payload: &serde_json::Value) {
    // PostgreSQL's trim(worker_id) strips ASCII spaces only, so E'\t' persists
    // past chk_job_queue_worker_id_not_blank and exercises LeasedBlankOwner.
    let leased_cases: [(&str, JobLeaseDecodeError); 7] = [
        (
            "UPDATE job_queue SET attempt = 0 WHERE id = $1",
            JobLeaseDecodeError::NonPositiveAttempt {
                status: JobStatus::Leased,
            },
        ),
        (
            "UPDATE job_queue SET worker_id = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingOwner,
        ),
        (
            "UPDATE job_queue SET worker_id = E'\\t' WHERE id = $1",
            JobLeaseDecodeError::LeasedBlankOwner,
        ),
        (
            "UPDATE job_queue SET lease_expires_at = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingExpiry,
        ),
        (
            "UPDATE job_queue SET last_heartbeat_at = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingHeartbeat,
        ),
        (
            "UPDATE job_queue SET started_at = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingStartedAt,
        ),
        (
            "UPDATE job_queue SET finished_at = now() WHERE id = $1",
            JobLeaseDecodeError::LeasedHasFinishedAt,
        ),
    ];

    for (sql, expected) in leased_cases {
        let job_id = enqueue_test_job(pool, JOB_TYPE, None, payload).await;
        let _claim = claim_one_job(pool, SECRET_MARKER).await;
        run_update(pool, sql, job_id).await;
        assert_lease_decode_error(
            get_job_by_id(pool, None, job_id)
                .await
                .expect_err("get_job_by_id must reject contradictory LEASED row"),
            expected,
        );
        delete_job_row(pool, job_id).await;
    }
}

async fn assert_terminal_contradictions(
    pool: &sqlx::PgPool,
    payload: &serde_json::Value,
    terminal_status: JobStatus,
) {
    let terminal_cases: [(&str, JobLeaseDecodeError); 6] = [
        (
            "UPDATE job_queue SET attempt = 0 WHERE id = $1",
            JobLeaseDecodeError::NonPositiveAttempt {
                status: terminal_status,
            },
        ),
        (
            "UPDATE job_queue SET worker_id = 'secret-lease-decode-sentinel' WHERE id = $1",
            JobLeaseDecodeError::TerminalHasLeaseOwner {
                status: terminal_status,
            },
        ),
        (
            "UPDATE job_queue SET lease_expires_at = now() WHERE id = $1",
            JobLeaseDecodeError::TerminalHasLeaseExpiry {
                status: terminal_status,
            },
        ),
        (
            "UPDATE job_queue SET last_heartbeat_at = now() WHERE id = $1",
            JobLeaseDecodeError::TerminalHasHeartbeat {
                status: terminal_status,
            },
        ),
        (
            "UPDATE job_queue SET started_at = NULL WHERE id = $1",
            JobLeaseDecodeError::TerminalMissingStartedAt {
                status: terminal_status,
            },
        ),
        (
            "UPDATE job_queue SET finished_at = NULL WHERE id = $1",
            JobLeaseDecodeError::TerminalMissingFinishedAt {
                status: terminal_status,
            },
        ),
    ];

    for (sql, expected) in terminal_cases {
        let job_id = enqueue_test_job(pool, JOB_TYPE, None, payload).await;
        let claim = claim_one_job(pool, "worker-terminal").await;
        let owner = claim.owner().expect("claimed owner");
        match terminal_status {
            JobStatus::Succeeded => {
                complete_job_success(
                    pool,
                    claim.id,
                    claim.run_number,
                    claim.attempt(),
                    owner,
                    None,
                )
                .await
                .expect("complete success");
            }
            JobStatus::DeadLettered => {
                complete_job_failure(
                    pool,
                    claim.id,
                    claim.run_number,
                    claim.attempt(),
                    owner,
                    &JobFailureUpdate::new(
                        JobFailureKind::Terminal,
                        "job.test.terminal",
                        "terminal",
                        None,
                    ),
                )
                .await
                .expect("complete dead letter");
            }
            _ => unreachable!(),
        }
        run_update(pool, sql, job_id).await;
        assert_lease_decode_error(
            get_job_by_id(pool, None, job_id)
                .await
                .expect_err("get_job_by_id must reject contradictory terminal row"),
            expected,
        );
        delete_job_row(pool, job_id).await;
    }
}

async fn assert_canceled_contradictions(pool: &sqlx::PgPool, payload: &serde_json::Value) {
    let canceled_cases: [(&str, JobLeaseDecodeError); 6] = [
        (
            "UPDATE job_queue SET worker_id = 'secret-lease-decode-sentinel' WHERE id = $1",
            JobLeaseDecodeError::TerminalHasLeaseOwner {
                status: JobStatus::Canceled,
            },
        ),
        (
            "UPDATE job_queue SET last_heartbeat_at = now() WHERE id = $1",
            JobLeaseDecodeError::TerminalHasHeartbeat {
                status: JobStatus::Canceled,
            },
        ),
        (
            "UPDATE job_queue SET finished_at = NULL WHERE id = $1",
            JobLeaseDecodeError::TerminalMissingFinishedAt {
                status: JobStatus::Canceled,
            },
        ),
        (
            "UPDATE job_queue SET started_at = now() WHERE id = $1",
            JobLeaseDecodeError::UnattemptedRowHasStartedAt {
                status: JobStatus::Canceled,
            },
        ),
        (
            "UPDATE job_queue SET lease_expires_at = now() WHERE id = $1",
            JobLeaseDecodeError::CanceledQuiescenceWithoutAttempt,
        ),
        (
            "UPDATE job_queue SET attempt = 1, started_at = NULL WHERE id = $1",
            JobLeaseDecodeError::AttemptedRowMissingStartedAt {
                status: JobStatus::Canceled,
            },
        ),
    ];

    for (sql, expected) in canceled_cases {
        let job_id = enqueue_test_job(pool, JOB_TYPE, None, payload).await;
        let _ = cancel_job(pool, None, job_id, Some("cancel pending"))
            .await
            .expect("cancel pending");
        run_update(pool, sql, job_id).await;
        assert_lease_decode_error(
            get_job_by_id(pool, None, job_id)
                .await
                .expect_err("get_job_by_id must reject contradictory CANCELED row"),
            expected,
        );
        delete_job_row(pool, job_id).await;
    }
}

#[tokio::test]
async fn job_queue_reads_reject_every_contradictory_persisted_lease_shape() {
    let (pool, database) = setup_ephemeral_pool("postgres_job_lease_decode_reads", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "secret": SECRET_MARKER });

    assert_pending_contradictions(&pool, &payload).await;
    assert_leased_contradictions(&pool, &payload).await;
    assert_terminal_contradictions(&pool, &payload, JobStatus::Succeeded).await;
    assert_terminal_contradictions(&pool, &payload, JobStatus::DeadLettered).await;
    assert_canceled_contradictions(&pool, &payload).await;

    teardown_ephemeral_pool(pool, database).await;
}

async fn enqueue_and_expire_healthy_resource_job(
    pool: &DbPool,
    payload: &serde_json::Value,
    resource_key: &str,
) -> Uuid {
    // Seed a quiesced canceled execution-resource claim that is released only
    // by post-commit coordination cleanup after the reaper batch commits.
    let canceled_id = enqueue_job_with_execution_resource(
        pool,
        &JobEnqueue {
            job_type: JobType::new(JOB_TYPE),
            organization_id: None,
            payload,
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: None,
        },
        resource_key,
    )
    .await
    .expect("enqueue quiesced resource job")
    .job_id;
    let canceled_claim = claim_one_job(pool, "worker-quiesced-resource").await;
    assert_eq!(canceled_claim.id, canceled_id);
    let _ = cancel_job(pool, None, canceled_id, Some("seed quiesced resource"))
        .await
        .expect("cancel live resource job");
    run_update(
        pool,
        "UPDATE job_execution_resource_claims
         SET release_after = now() - interval '10 seconds'
         WHERE job_id = $1",
        canceled_id,
    )
    .await;

    let job_id = enqueue_test_job(pool, JOB_TYPE, None, payload).await;
    let claim = claim_one_job(pool, "worker-healthy-reap").await;
    assert_eq!(claim.id, job_id);
    run_update(
        pool,
        "UPDATE job_queue SET lease_expires_at = now() - interval '10 seconds' WHERE id = $1",
        job_id,
    )
    .await;
    job_id
}

async fn assert_reaper_isolates_corrupt_and_recovers_healthy(
    pool: &DbPool,
    corrupt_job_id: Uuid,
    healthy_job_id: Uuid,
    expected: JobLeaseDecodeError,
) {
    let result = reap_expired_leases_with_diagnostics(pool, 10, 60_000)
        .await
        .expect("malformed row must be deferred without failing healthy rows");

    assert_eq!(result.summary.processed, 1);
    assert_eq!(result.reaped_leases.len(), 1);
    assert_eq!(result.reaped_leases[0].job_id, healthy_job_id);
    assert_eq!(result.reaped_leases[0].worker_id, "worker-healthy-reap");
    assert_eq!(
        result.execution_resource_claims_released, 1,
        "post-commit coordination cleanup must still run"
    );

    assert_eq!(result.deferred_row_error_count, 1);
    assert_eq!(result.deferred_row_errors.len(), 1);
    let deferred = &result.deferred_row_errors[0];
    assert_eq!(deferred.job_id, corrupt_job_id);
    assert_eq!(deferred.error_code, "job.invalid_persisted_lease_state");
    assert_eq!(deferred.lease_decode_error, Some(expected));
    assert!(!deferred.error_message.contains(SECRET_MARKER));

    let (status, lease_expires_at, next_run_at): (String, Option<DateTime<Utc>>, DateTime<Utc>) =
        sqlx::query_as(
            "SELECT status::text, lease_expires_at, next_run_at FROM job_queue WHERE id = $1",
        )
        .bind(corrupt_job_id)
        .fetch_one(pool)
        .await
        .expect("load deferred corrupt row");
    assert_eq!(status, "LEASED");
    assert!(
        lease_expires_at.expect("deferred lease_expires_at") < Utc::now(),
        "deferring a corrupt row must keep its expired lease fenced"
    );
    assert!(
        next_run_at > Utc::now(),
        "deferred corrupt row must postpone only its reaper retry schedule on next_run_at"
    );
}

#[tokio::test]
async fn reaper_isolates_malformed_leases_and_recovers_healthy_rows_in_same_batch() {
    let (pool, database) = setup_ephemeral_pool("postgres_job_lease_decode_reaper", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "secret": SECRET_MARKER });

    let reaper_cases: [(&str, JobLeaseDecodeError); 6] = [
        (
            "UPDATE job_queue SET worker_id = NULL, lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingOwner,
        ),
        (
            "UPDATE job_queue SET worker_id = E'\\t', lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            JobLeaseDecodeError::LeasedBlankOwner,
        ),
        (
            "UPDATE job_queue SET last_heartbeat_at = NULL, lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingHeartbeat,
        ),
        (
            "UPDATE job_queue SET started_at = NULL, lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingStartedAt,
        ),
        (
            "UPDATE job_queue SET finished_at = now(), lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            JobLeaseDecodeError::LeasedHasFinishedAt,
        ),
        (
            "DELETE FROM job_attempts WHERE job_id = $1",
            JobLeaseDecodeError::MissingAttemptRow,
        ),
    ];

    for (idx, (sql, expected)) in reaper_cases.into_iter().enumerate() {
        let corrupt_job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
        let _corrupt_claim = claim_one_job(&pool, SECRET_MARKER).await;
        run_update(&pool, sql, corrupt_job_id).await;
        run_update(
            &pool,
            "UPDATE job_queue SET lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
            corrupt_job_id,
        )
        .await;

        let healthy_job_id = enqueue_and_expire_healthy_resource_job(
            &pool,
            &payload,
            &format!("reaper-isolate-case-{idx}"),
        )
        .await;
        assert_reaper_isolates_corrupt_and_recovers_healthy(
            &pool,
            corrupt_job_id,
            healthy_job_id,
            expected,
        )
        .await;
        delete_job_row(&pool, healthy_job_id).await;
        delete_job_row(&pool, corrupt_job_id).await;
    }

    // Contradictory WORKER_PRESTART attempt with a legacy running event is
    // also isolated while a healthy lease in the same batch commits, and a
    // subsequent pass recovers another healthy lease without deleting it.
    let prestart_job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
    let prestart_claim = claim_prestart_jobs(&pool, "worker-prestart-corrupt", 30, 1)
        .await
        .expect("claim prestart")
        .pop()
        .expect("one prestart claim");
    sqlx::query(
        "INSERT INTO job_events (job_id, run_number, attempt, event_type, stage, payload)
         VALUES ($1, $2, $3, 'STAGE_CHANGED', 'running', '{}'::jsonb)",
    )
    .bind(prestart_job_id)
    .bind(prestart_claim.run_number)
    .bind(prestart_claim.attempt())
    .execute(&pool)
    .await
    .expect("inject legacy running event on unstarted prestart attempt");
    run_update(
        &pool,
        "UPDATE job_queue SET lease_expires_at = now() - interval '20 seconds' WHERE id = $1",
        prestart_job_id,
    )
    .await;

    let healthy_first =
        enqueue_and_expire_healthy_resource_job(&pool, &payload, "reaper-isolate-prestart-1").await;
    assert_reaper_isolates_corrupt_and_recovers_healthy(
        &pool,
        prestart_job_id,
        healthy_first,
        JobLeaseDecodeError::PrestartAttemptHasLegacyStartEvent,
    )
    .await;

    // Without deleting the deferred malformed row, a subsequent pass recovers
    // a new healthy expired lease cleanly.
    let healthy_second =
        enqueue_and_expire_healthy_resource_job(&pool, &payload, "reaper-isolate-prestart-2").await;
    let second_pass = reap_expired_leases_with_diagnostics(&pool, 10, 60_000)
        .await
        .expect("subsequent pass must recover healthy lease while bad row is deferred");
    assert_eq!(second_pass.summary.processed, 1);
    assert_eq!(second_pass.reaped_leases[0].job_id, healthy_second);
    assert_eq!(second_pass.deferred_row_error_count, 0);
    assert_eq!(second_pass.execution_resource_claims_released, 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn cancel_validates_source_lease_before_erasing_evidence() {
    let (pool, database) = setup_ephemeral_pool("postgres_job_lease_decode_cancel", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "secret": SECRET_MARKER });

    // A LEASED row that lost its lease_expires_at must return
    // LeasedMissingExpiry instead of silently becoming PendingAfterAttempt.
    let leased_cases: [(&str, JobLeaseDecodeError); 5] = [
        (
            "UPDATE job_queue SET lease_expires_at = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingExpiry,
        ),
        (
            "UPDATE job_queue SET worker_id = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingOwner,
        ),
        (
            "UPDATE job_queue SET worker_id = E'\\t' WHERE id = $1",
            JobLeaseDecodeError::LeasedBlankOwner,
        ),
        (
            "UPDATE job_queue SET last_heartbeat_at = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingHeartbeat,
        ),
        (
            "UPDATE job_queue SET started_at = NULL WHERE id = $1",
            JobLeaseDecodeError::LeasedMissingStartedAt,
        ),
    ];

    for (sql, expected) in leased_cases {
        let job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
        let _claim = claim_one_job(&pool, SECRET_MARKER).await;
        run_update(&pool, sql, job_id).await;
        assert_lease_decode_error(
            cancel_job(&pool, None, job_id, Some("cancel corrupt leased"))
                .await
                .expect_err("cancel must reject contradictory LEASED row before updating it"),
            expected,
        );
        let status: String = sqlx::query_scalar("SELECT status::text FROM job_queue WHERE id = $1")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .expect("load uncanceled corrupt row");
        assert_eq!(status, "LEASED");
        let canceled_events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM job_events WHERE job_id = $1 AND event_type = 'CANCELED'",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("count canceled events");
        assert_eq!(canceled_events, 0);
        delete_job_row(&pool, job_id).await;
    }

    // A PENDING row carrying an active lease owner must also fail before
    // cancellation clears worker_id.
    let pending_job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
    run_update(
        &pool,
        "UPDATE job_queue SET worker_id = 'secret-lease-decode-sentinel' WHERE id = $1",
        pending_job_id,
    )
    .await;
    assert_lease_decode_error(
        cancel_job(&pool, None, pending_job_id, Some("cancel corrupt pending"))
            .await
            .expect_err("cancel must reject contradictory PENDING row before updating it"),
        JobLeaseDecodeError::PendingHasLeaseOwner,
    );
    delete_job_row(&pool, pending_job_id).await;

    // Healthy leased cancellation still preserves the live quiescence deadline.
    let healthy_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
    let healthy_claim = claim_one_job(&pool, "worker-cancel-healthy").await;
    let canceled = cancel_job(&pool, None, healthy_id, Some("healthy cancel"))
        .await
        .expect("healthy leased cancel succeeds");
    assert!(matches!(
        canceled.lease,
        JobLeaseState::Canceled {
            canceled_lease: CanceledJobLease::Leased { quiescence_until, .. },
            ..
        } if Some(quiescence_until) == healthy_claim.lease_expiry()
    ));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn payload_update_release_requeue_and_replay_decode_through_job_lease_state() {
    let (pool, database) = setup_ephemeral_pool("postgres_job_lease_decode_paths", 4).await;
    register_test_job_definition(&pool, JOB_TYPE).await;

    let organization_id = Uuid::from_u128(99);
    let payload = json!({ "items": [], "secret": SECRET_MARKER });

    // 1. update_job_payload_uuid_array_field rejects contradictory PENDING row.
    let payload_job_id = enqueue_test_job(&pool, JOB_TYPE, Some(organization_id), &payload).await;
    run_update(
        &pool,
        "UPDATE job_queue SET worker_id = 'secret-lease-decode-sentinel' WHERE id = $1",
        payload_job_id,
    )
    .await;
    assert_lease_decode_error(
        update_job_payload_uuid_array_field(
            &pool,
            organization_id,
            payload_job_id,
            JobType::new(JOB_TYPE),
            "items",
            &[Uuid::from_u128(1)],
        )
        .await
        .expect_err("payload update must reject contradictory PENDING lease row"),
        JobLeaseDecodeError::PendingHasLeaseOwner,
    );
    sqlx::query("DELETE FROM job_queue WHERE id = $1")
        .bind(payload_job_id)
        .execute(&pool)
        .await
        .expect("clean up payload job");

    // 2. release_unstarted_job_claim miss classification rejects contradictory LEASED row.
    let release_job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
    let release_claim = claim_prestart_jobs(&pool, "worker-release-owner", 30, 1)
        .await
        .expect("claim prestart job")
        .pop()
        .expect("one prestart claim");
    run_update(
        &pool,
        "UPDATE job_queue SET last_heartbeat_at = NULL WHERE id = $1",
        release_job_id,
    )
    .await;
    assert_lease_decode_error(
        release_unstarted_job_claim(
            &pool,
            JobLeaseIdentity::new(
                release_job_id,
                release_claim.run_number,
                release_claim.attempt(),
                "worker-other",
            ),
            "test miss decode",
            0,
        )
        .await
        .expect_err("release miss classification must reject contradictory LEASED row"),
        JobLeaseDecodeError::LeasedMissingHeartbeat,
    );
    sqlx::query("DELETE FROM job_queue WHERE id = $1")
        .bind(release_job_id)
        .execute(&pool)
        .await
        .expect("clean up release job");

    // 3. compare_and_requeue rejects contradictory DEAD_LETTERED row.
    let requeue_job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
    let requeue_claim = claim_one_job(&pool, "worker-requeue-decode").await;
    complete_job_failure(
        &pool,
        requeue_claim.id,
        requeue_claim.run_number,
        requeue_claim.attempt(),
        requeue_claim.owner().expect("owner"),
        &JobFailureUpdate::new(JobFailureKind::Terminal, "job.test.dead", "dead", None),
    )
    .await
    .expect("dead-letter job");
    run_update(
        &pool,
        "UPDATE job_queue SET finished_at = NULL WHERE id = $1",
        requeue_job_id,
    )
    .await;
    assert_lease_decode_error(
        compare_and_requeue_job(
            &pool,
            CompareAndRequeueJob {
                scope: JobScope::Global,
                job_id: requeue_job_id,
                expected_status: RequeueableJobStatus::DeadLettered,
                expected_run_number: requeue_claim.run_number,
                state_policy: JobRequeueStatePolicy::ResetProgressAndCheckpoint,
                reason: "test requeue decode",
            },
        )
        .await
        .expect_err("compare-and-requeue must reject contradictory DEAD_LETTERED row"),
        JobLeaseDecodeError::TerminalMissingFinishedAt {
            status: JobStatus::DeadLettered,
        },
    );
    sqlx::query("DELETE FROM job_queue WHERE id = $1")
        .bind(requeue_job_id)
        .execute(&pool)
        .await
        .expect("clean up requeue job");

    // 4. compare_and_replay rejects contradictory SUCCEEDED row.
    let replay_job_id = enqueue_test_job(&pool, JOB_TYPE, None, &payload).await;
    let replay_claim = claim_one_job(&pool, "worker-replay-decode").await;
    complete_job_success(
        &pool,
        replay_claim.id,
        replay_claim.run_number,
        replay_claim.attempt(),
        replay_claim.owner().expect("owner"),
        None,
    )
    .await
    .expect("succeed job");
    run_update(
        &pool,
        "UPDATE job_queue SET worker_id = 'secret-lease-decode-sentinel' WHERE id = $1",
        replay_job_id,
    )
    .await;
    assert_lease_decode_error(
        compare_and_replay_succeeded_job(
            &pool,
            CompareAndReplaySucceededJob {
                scope: JobScope::Global,
                source_job_id: replay_job_id,
                expected_run_number: replay_claim.run_number,
                replay_request_key: "decode-check-replay-key",
                reason: "test replay decode",
            },
        )
        .await
        .expect_err("compare-and-replay must reject contradictory SUCCEEDED row"),
        JobLeaseDecodeError::TerminalHasLeaseOwner {
            status: JobStatus::Succeeded,
        },
    );

    teardown_ephemeral_pool(pool, database).await;
}
