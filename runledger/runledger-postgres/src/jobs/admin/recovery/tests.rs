use runledger_core::jobs::{JobFailureKind, JobStatus, JobType};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;

use super::{
    MAX_REQUEUE_LOCK_CLASSIFICATION_ATTEMPTS, classify_missing_job_cancellation,
    compare_and_requeue_job_read_committed_tx_inner, rollback_cancellation,
};
use crate::jobs::transaction_isolation::ensure_read_committed_tx;
use crate::jobs::{
    CompareAndRequeueJob, CompareAndRequeueJobOutcome, JobDefinitionUpsert, JobEnqueue,
    JobFailureUpdate, JobRequeueStatePolicy, JobScope, RequeueableJobStatus, claim_jobs,
    complete_job_failure, enqueue_job, upsert_job_definition_tx,
};

#[tokio::test]
async fn rollback_failure_keeps_successful_missing_job_classification() {
    let (pool, database) = setup_ephemeral_pool("cancellation_missing_rollback", 2).await;
    let mut tx = pool
        .begin()
        .await
        .expect("begin cancellation classification");
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .expect("identify exact transaction backend");
    let operation = classify_missing_job_cancellation(
        &mut tx,
        crate::jobs::JobCancellationScope::Global,
        sqlx::types::Uuid::nil(),
    )
    .await
    .expect("missing-job classification succeeds");
    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(&pool)
        .await
        .expect("terminate exact classified transaction");
    let error = rollback_cancellation(tx, operation).await;
    teardown_ephemeral_pool(pool, database).await;
    assert!(terminated);
    let crate::Error::RollbackFailure(pair) = error else {
        panic!("failed rollback must retain the classified operation");
    };
    let crate::Error::QueryError(operation) = pair.operation else {
        panic!("original missing-job classification must remain concrete");
    };
    assert_eq!(operation.code(), "job.not_found");
    assert!(matches!(
        pair.rollback,
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) | sqlx::Error::Database(_)
    ));
}

async fn upsert_snapshot_race_job_definition(pool: &crate::DbPool, job_type: &str) {
    let mut definition_tx = pool.begin().await.expect("begin definition transaction");
    upsert_job_definition_tx(
        &mut definition_tx,
        &JobDefinitionUpsert {
            job_type: JobType::new(job_type),
            version: 1,
            max_attempts: 3,
            default_timeout_seconds: 60,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    definition_tx.commit().await.expect("commit job definition");
}

#[tokio::test]
async fn compare_and_requeue_retries_lock_when_later_snapshot_matches_expectation() {
    const JOB_TYPE: &str = "jobs.test.compare_requeue_snapshot_race";

    let (pool, database) = setup_ephemeral_pool("postgres_compare_requeue_snapshot_race", 4).await;
    upsert_snapshot_race_job_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "case": "snapshot-race" });
    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new(JOB_TYPE),
            organization_id: None,
            payload: &payload,
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: None,
        },
    )
    .await
    .expect("enqueue job");
    let claim = claim_jobs(&pool, "worker-snapshot-race", 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("one job should be claimed");
    let worker_id = claim
        .owner()
        .expect("claimed job should have a worker id")
        .to_owned();

    let mut transition = Some((claim.id, claim.run_number, claim.attempt(), worker_id));
    let transition_pool = pool.clone();
    let mut recovery_tx = pool.begin().await.expect("begin recovery transaction");
    let outcome = {
        let mut read_committed_tx = ensure_read_committed_tx(
            &mut recovery_tx,
            "compare-and-requeue snapshot race test",
            "test.compare_and_requeue_unsupported_isolation",
            "Test requires READ COMMITTED transaction isolation.",
        )
        .await
        .expect("validate recovery transaction isolation");
        compare_and_requeue_job_read_committed_tx_inner(
            &mut read_committed_tx,
            CompareAndRequeueJob {
                scope: JobScope::Global,
                job_id,
                expected_status: RequeueableJobStatus::DeadLettered,
                expected_run_number: claim.run_number,
                state_policy: JobRequeueStatePolicy::PreserveProgressAndCheckpoint,
                reason: "recover terminal transition observed by later snapshot",
            },
            || std::future::ready(Ok::<(), crate::Error>(())),
            || {
                let transition = transition.take();
                let transition_pool = transition_pool.clone();
                async move {
                    if let Some((job_id, run_number, attempt, worker_id)) = transition {
                        complete_job_failure(
                            &transition_pool,
                            job_id,
                            run_number,
                            attempt,
                            &worker_id,
                            &JobFailureUpdate::new(
                                JobFailureKind::Terminal,
                                "job.test.snapshot_race",
                                "terminal transition between recovery reads",
                                None,
                            ),
                        )
                        .await?;
                    }
                    Ok(())
                }
            },
        )
        .await
        .expect("recovery should retry the exact lock")
    };

    let CompareAndRequeueJobOutcome::Requeued { before, after, .. } = outcome else {
        panic!("later exact snapshot must requeue instead of returning mismatch");
    };
    assert_eq!(before.status(), JobStatus::DeadLettered);
    assert_eq!(before.run_number, claim.run_number);
    assert_eq!(after.status(), JobStatus::Pending);
    assert_eq!(after.run_number, claim.run_number + 1);
    recovery_tx.commit().await.expect("commit recovery");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn compare_and_requeue_returns_conflict_after_bounded_lock_classification_retries() {
    const JOB_TYPE: &str = "jobs.test.compare_requeue_retry_exhausted";

    let (pool, database) =
        setup_ephemeral_pool("postgres_compare_requeue_retry_exhausted", 4).await;
    upsert_snapshot_race_job_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "case": "retry-exhausted" });
    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new(JOB_TYPE),
            organization_id: None,
            payload: &payload,
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: None,
        },
    )
    .await
    .expect("enqueue job");
    let claim = claim_jobs(&pool, "worker-requeue-retry-exhausted", 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("one job should be claimed");
    complete_job_failure(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt(),
        claim.owner().expect("claimed job has owner"),
        &JobFailureUpdate::new(
            JobFailureKind::Terminal,
            "job.test.retry_exhausted",
            "seed dead-lettered row",
            None,
        ),
    )
    .await
    .expect("dead-letter job");

    let mut lock_attempts = 0usize;
    let before_pool = pool.clone();
    let after_pool = pool.clone();
    let mut recovery_tx = pool.begin().await.expect("begin recovery transaction");
    let error = {
        let mut read_committed_tx = ensure_read_committed_tx(
            &mut recovery_tx,
            "compare-and-requeue retry exhaustion test",
            "test.compare_and_requeue_unsupported_isolation",
            "Test requires READ COMMITTED transaction isolation.",
        )
        .await
        .expect("validate recovery transaction isolation");
        compare_and_requeue_job_read_committed_tx_inner(
            &mut read_committed_tx,
            CompareAndRequeueJob {
                scope: JobScope::Global,
                job_id,
                expected_status: RequeueableJobStatus::DeadLettered,
                expected_run_number: claim.run_number,
                state_policy: JobRequeueStatePolicy::PreserveProgressAndCheckpoint,
                reason: "exhaust bounded retry loop",
            },
            || {
                lock_attempts += 1;
                let before_pool = before_pool.clone();
                async move {
                    sqlx::query(
                        "UPDATE job_queue
                         SET status = 'PENDING', finished_at = NULL
                         WHERE id = $1",
                    )
                    .bind(job_id)
                    .execute(&before_pool)
                    .await
                    .map_err(crate::Error::from_query_sqlx)?;
                    Ok(())
                }
            },
            || {
                let after_pool = after_pool.clone();
                async move {
                    sqlx::query(
                        "UPDATE job_queue
                         SET status = 'DEAD_LETTERED', finished_at = now()
                         WHERE id = $1",
                    )
                    .bind(job_id)
                    .execute(&after_pool)
                    .await
                    .map_err(crate::Error::from_query_sqlx)?;
                    Ok(())
                }
            },
        )
        .await
        .expect_err("bounded retry loop must stop and return conflict")
    };
    recovery_tx.rollback().await.expect("rollback recovery");

    assert_eq!(lock_attempts, MAX_REQUEUE_LOCK_CLASSIFICATION_ATTEMPTS);
    let crate::Error::QueryError(error) = error else {
        panic!("expected query error");
    };
    assert_eq!(error.category(), crate::QueryErrorCategory::Conflict);
    assert_eq!(error.code(), "job.compare_and_requeue_retry_exhausted");

    teardown_ephemeral_pool(pool, database).await;
}
