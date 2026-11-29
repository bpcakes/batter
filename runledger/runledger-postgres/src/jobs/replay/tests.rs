use runledger_core::jobs::JobType;
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;

use super::candidate::MAX_REPLAY_LOCK_CLASSIFICATION_ATTEMPTS;
use super::{
    CompareAndReplaySucceededJob, CompareAndReplaySucceededJobOutcome,
    compare_and_replay_succeeded_job_read_committed_tx_inner,
};
use crate::jobs::transaction_isolation::ensure_read_committed_tx;
use crate::jobs::{
    JobDefinitionUpsert, JobEnqueue, JobEnqueueDisposition, JobScope, claim_jobs,
    complete_job_success, enqueue_job, upsert_job_definition_tx,
};

async fn upsert_replay_test_definition(pool: &crate::DbPool, job_type: &str) {
    let mut tx = pool.begin().await.expect("begin definition tx");
    upsert_job_definition_tx(
        &mut tx,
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
    .expect("upsert definition");
    tx.commit().await.expect("commit definition");
}

#[tokio::test]
async fn compare_and_replay_retries_lock_when_source_succeeds_between_reads() {
    const JOB_TYPE: &str = "jobs.test.compare_replay_snapshot_race";

    let (pool, database) = setup_ephemeral_pool("postgres_compare_replay_snapshot_race", 4).await;
    upsert_replay_test_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "case": "replay-snapshot-race" });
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
    let claim = claim_jobs(&pool, "worker-replay-snapshot-race", 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("one job claimed");
    let mut transition = Some((
        claim.id,
        claim.run_number,
        claim.attempt(),
        claim.owner().expect("claimed owner").to_owned(),
    ));
    let transition_pool = pool.clone();

    let mut replay_tx = pool.begin().await.expect("begin replay tx");
    let outcome = {
        let mut read_committed_tx = ensure_read_committed_tx(
            &mut replay_tx,
            "compare-and-replay snapshot race test",
            "test.compare_and_replay_unsupported_isolation",
            "Test requires READ COMMITTED transaction isolation.",
        )
        .await
        .expect("validate replay tx isolation");
        compare_and_replay_succeeded_job_read_committed_tx_inner(
            &mut read_committed_tx,
            CompareAndReplaySucceededJob {
                scope: JobScope::Global,
                source_job_id: job_id,
                expected_run_number: claim.run_number,
                replay_request_key: "replay-snapshot-race-key",
                reason: "retry lock after concurrent completion",
            },
            || std::future::ready(Ok::<(), crate::Error>(())),
            || {
                let transition = transition.take();
                let transition_pool = transition_pool.clone();
                async move {
                    if let Some((job_id, run_number, attempt, worker_id)) = transition {
                        complete_job_success(
                            &transition_pool,
                            job_id,
                            run_number,
                            attempt,
                            &worker_id,
                            None,
                        )
                        .await?;
                    }
                    Ok(())
                }
            },
        )
        .await
        .expect("replay should retry the exact lock")
    };

    let CompareAndReplaySucceededJobOutcome::Replayed {
        source_job_id,
        source_run_number,
        replay,
    } = outcome
    else {
        panic!("later succeeded snapshot must replay instead of returning mismatch");
    };
    assert_eq!(source_job_id, job_id);
    assert_eq!(source_run_number, claim.run_number);
    assert_eq!(replay.disposition, JobEnqueueDisposition::Inserted);
    replay_tx.commit().await.expect("commit replay");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn compare_and_replay_returns_conflict_after_bounded_lock_classification_retries() {
    const JOB_TYPE: &str = "jobs.test.compare_replay_retry_exhausted";

    let (pool, database) = setup_ephemeral_pool("postgres_compare_replay_retry_exhausted", 4).await;
    upsert_replay_test_definition(&pool, JOB_TYPE).await;

    let payload = json!({ "case": "replay-retry-exhausted" });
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
    let claim = claim_jobs(&pool, "worker-replay-retry-exhausted", 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("one job claimed");
    complete_job_success(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt(),
        claim.owner().expect("claimed owner"),
        None,
    )
    .await
    .expect("succeed job");

    let mut lock_attempts = 0usize;
    let before_pool = pool.clone();
    let after_pool = pool.clone();
    let mut replay_tx = pool.begin().await.expect("begin replay tx");
    let error = {
        let mut read_committed_tx = ensure_read_committed_tx(
            &mut replay_tx,
            "compare-and-replay retry exhaustion test",
            "test.compare_and_replay_unsupported_isolation",
            "Test requires READ COMMITTED transaction isolation.",
        )
        .await
        .expect("validate replay tx isolation");
        compare_and_replay_succeeded_job_read_committed_tx_inner(
            &mut read_committed_tx,
            CompareAndReplaySucceededJob {
                scope: JobScope::Global,
                source_job_id: job_id,
                expected_run_number: claim.run_number,
                replay_request_key: "replay-retry-exhausted-key",
                reason: "exhaust bounded replay lock retries",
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
                         SET status = 'SUCCEEDED', finished_at = now()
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
    replay_tx.rollback().await.expect("rollback replay");

    assert_eq!(lock_attempts, MAX_REPLAY_LOCK_CLASSIFICATION_ATTEMPTS);
    let crate::Error::QueryError(error) = error else {
        panic!("expected query error");
    };
    assert_eq!(error.category(), crate::QueryErrorCategory::Conflict);
    assert_eq!(error.code(), "job.compare_and_replay_retry_exhausted");

    teardown_ephemeral_pool(pool, database).await;
}
