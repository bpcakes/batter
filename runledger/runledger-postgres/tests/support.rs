#![allow(
    dead_code,
    reason = "each integration-test crate uses a different subset of this shared support module"
)]

use runledger_core::jobs::{JobStatus, JobType};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    CanceledJobLease, ClaimedJob, JobAttemptNumber, JobDefinitionUpsert, JobEnqueue, JobLeaseOwner,
    JobLeaseState, claim_jobs, enqueue_job, upsert_job_definition_tx,
};
use serde_json::Value;
use sqlx::types::Uuid;

pub async fn profiled_database(pool: &DbPool) -> runledger_postgres::RunledgerDatabase {
    use runledger_postgres::{PgSessionProfile, PgSessionTimeouts};
    let options = pool.connect_options();
    let login = options.get_username();
    let profile = PgSessionProfile::new(
        login,
        login,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid test profile");
    runledger_postgres::low_level::connect_database((*options).clone(), profile, 1)
        .await
        .expect("profiled test database")
}

/// Explicit public/direct-login policy for legacy migration fixtures. This is
/// test setup, not an API that infers production policy from a pool.
pub async fn migrate_profiled(
    pool: &DbPool,
) -> Result<(), runledger_postgres::SchemaCompatibilityError> {
    let database = profiled_database(pool).await;
    let result = runledger_postgres::migrate_after_idempotency_cutover(&database).await;
    database.pool().close().await;
    result
}

pub async fn verify_profiled(
    pool: &DbPool,
) -> Result<
    runledger_postgres::SchemaCompatibilitySnapshot,
    runledger_postgres::SchemaCompatibilityError,
> {
    let database = profiled_database(pool).await;
    let result =
        runledger_postgres::ensure_schema_compatible_after_idempotency_cutover(&database).await;
    database.pool().close().await;
    result
}

pub async fn register_test_job_definition(pool: &DbPool, job_type: &str) {
    let mut tx = pool.begin().await.expect("begin definition transaction");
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

pub async fn enqueue_test_job(
    pool: &DbPool,
    job_type: &str,
    organization_id: Option<Uuid>,
    payload: &Value,
) -> Uuid {
    enqueue_job(
        pool,
        &JobEnqueue {
            job_type: JobType::new(job_type),
            organization_id,
            payload,
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: None,
        },
    )
    .await
    .expect("enqueue test job")
}

/// Reads the generation that no library API exposes, for tests that build an
/// identity with one deliberately wrong field.
pub async fn claim_generation(pool: &DbPool, job_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT claim_generation FROM job_queue WHERE id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .expect("read claim generation")
}

pub async fn claim_one_job(pool: &DbPool, worker_id: &str) -> ClaimedJob {
    claim_jobs(pool, worker_id, 30, 1)
        .await
        .expect("claim job")
        .pop()
        .expect("one job should be claimable")
}

pub fn test_lease_for_status(status: JobStatus) -> JobLeaseState {
    let now = chrono::Utc::now();
    let attempt = JobAttemptNumber::new(1).expect("positive attempt");
    match status {
        JobStatus::Pending => JobLeaseState::Pending {
            next_run_at: now,
            prior_attempt: None,
        },
        JobStatus::Leased => JobLeaseState::Leased {
            reap_eligibility: runledger_postgres::jobs::ReapEligibility::OnExpiry,
            owner: JobLeaseOwner::new("worker-test").expect("non-blank owner"),
            expiry: now,
            heartbeat: now,
            started_at: now,
            attempt,
        },
        JobStatus::Succeeded => JobLeaseState::Succeeded {
            attempt,
            started_at: now,
            finished_at: now,
        },
        JobStatus::DeadLettered => JobLeaseState::DeadLettered {
            attempt,
            started_at: now,
            finished_at: now,
        },
        JobStatus::Canceled => JobLeaseState::Canceled {
            finished_at: now,
            canceled_lease: CanceledJobLease::PendingUnstarted,
        },
    }
}
