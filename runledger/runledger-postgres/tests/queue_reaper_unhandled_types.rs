use crate::support;

use std::time::Duration;

use runledger_core::jobs::{JobStatus, JobType};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobEnqueue, claim_jobs_for_types, claim_prestart_jobs_for_types, enqueue_job,
    enqueue_job_with_execution_resource, reap_expired_leases_for_types,
};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;
use sqlx::types::Uuid;

use support::{load_job, register_test_job_definition, test_job};

const HANDLED: JobType<'static> = JobType::new("jobs.test.reaper_unhandled.handled");
const UNHANDLED: JobType<'static> = JobType::new("jobs.test.reaper_unhandled.unhandled");

#[derive(Clone, Copy)]
enum Claim {
    Direct,
    Unstarted,
}

async fn expired_claim(
    pool: &DbPool,
    job_type: JobType<'static>,
    max_attempts: i32,
    claim: Claim,
    expired_seconds_ago: i32,
) -> Uuid {
    register_test_job_definition(pool, job_type.as_str()).await;
    let payload = json!({});
    let job = JobEnqueue {
        max_attempts: Some(max_attempts),
        ..test_job(job_type, &payload)
    };
    let job_id = enqueue_job(pool, &job).await.expect("enqueue job");
    let claimed = match claim {
        Claim::Direct => claim_jobs_for_types(pool, "lost-worker", 60, 1, &[job_type]).await,
        Claim::Unstarted => {
            claim_prestart_jobs_for_types(pool, "lost-worker", 60, 1, &[job_type]).await
        }
    }
    .expect("claim job");
    assert_eq!(claimed[0].id, job_id);
    sqlx::query(
        "UPDATE job_queue SET lease_expires_at = now() - make_interval(secs => $2::int4)
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(expired_seconds_ago)
    .execute(pool)
    .await
    .expect("expire lease");
    job_id
}

async fn reap_one(pool: &DbPool, unhandled_grace: Duration) -> Option<Uuid> {
    let result = reap_expired_leases_for_types(pool, 1, 60_000, &[HANDLED], unhandled_grace)
        .await
        .expect("reap expired leases");
    result.reaped_leases.first().map(|lease| lease.job_id)
}

#[tokio::test]
async fn an_unhandled_final_attempt_stays_leased_until_the_grace_has_passed() {
    let (pool, database) = setup_ephemeral_pool("reaper_unhandled_grace", 4).await;
    let job_id = expired_claim(&pool, UNHANDLED, 1, Claim::Direct, 300).await;

    assert_eq!(reap_one(&pool, Duration::MAX).await, None);
    assert_eq!(load_job(&pool, job_id).await.status, JobStatus::Leased);

    assert_eq!(reap_one(&pool, Duration::from_secs(60)).await, Some(job_id));
    assert_eq!(
        load_job(&pool, job_id).await.status,
        JobStatus::DeadLettered
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_held_final_attempt_takes_no_batch_slot_from_other_expired_leases() {
    let (pool, database) = setup_ephemeral_pool("reaper_unhandled_batch", 4).await;
    let held = expired_claim(&pool, UNHANDLED, 1, Claim::Direct, 400).await;
    let handled = expired_claim(&pool, HANDLED, 1, Claim::Direct, 300).await;
    let retryable = expired_claim(&pool, UNHANDLED, 2, Claim::Direct, 200).await;
    let unstarted = expired_claim(&pool, UNHANDLED, 1, Claim::Unstarted, 100).await;

    for (job_id, status) in [
        (handled, JobStatus::DeadLettered),
        (retryable, JobStatus::Pending),
        (unstarted, JobStatus::Pending),
    ] {
        assert_eq!(reap_one(&pool, Duration::MAX).await, Some(job_id));
        assert_eq!(load_job(&pool, job_id).await.status, status);
    }
    assert_eq!(load_job(&pool, held).await.status, JobStatus::Leased);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_held_final_attempt_does_not_hide_a_releasable_execution_resource() {
    let (pool, database) = setup_ephemeral_pool("reaper_unhandled_resource", 4).await;
    let payload = json!({});
    for (job_type, key) in [(UNHANDLED, "held"), (HANDLED, "releasable")] {
        register_test_job_definition(&pool, job_type.as_str()).await;
        let job = JobEnqueue {
            max_attempts: Some(1),
            ..test_job(job_type, &payload)
        };
        enqueue_job_with_execution_resource(&pool, &job, key)
            .await
            .expect("enqueue resource job");
        claim_jobs_for_types(&pool, "lost-worker", 60, 1, &[job_type])
            .await
            .expect("claim resource job");
    }
    sqlx::query(
        "UPDATE job_queue SET lease_expires_at = now() - interval '5 minutes'
         WHERE job_type = $1",
    )
    .bind(UNHANDLED.as_str())
    .execute(&pool)
    .await
    .expect("expire the held lease");
    sqlx::query(
        "UPDATE job_execution_resource_claims SET release_after = now() - interval '1 minute'
         WHERE resource_key = 'releasable'",
    )
    .execute(&pool)
    .await
    .expect("make one claim releasable");

    let result = reap_expired_leases_for_types(&pool, 1, 60_000, &[HANDLED], Duration::MAX)
        .await
        .expect("reap expired leases");

    assert_eq!(result.execution_resource_claims_released, 1);
    let left: Vec<String> =
        sqlx::query_scalar("SELECT resource_key FROM job_execution_resource_claims")
            .fetch_all(&pool)
            .await
            .expect("remaining claims");
    assert_eq!(left, ["held"]);

    teardown_ephemeral_pool(pool, database).await;
}
