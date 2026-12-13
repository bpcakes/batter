use runledger_core::jobs::JobType;
use runledger_postgres::jobs::{JobDefinitionUpsert, upsert_job_definition_tx};
use sqlx::PgPool;

pub(crate) async fn register_jobs(
    pool: &PgPool,
    types: &[JobType<'_>],
    max_attempts: i32,
    default_timeout_seconds: i32,
) {
    register_jobs_with_status(
        pool,
        types.iter().map(|&job| (job, true)),
        max_attempts,
        default_timeout_seconds,
    )
    .await;
}

pub(crate) async fn register_jobs_with_status<'a>(
    pool: &PgPool,
    jobs: impl IntoIterator<Item = (JobType<'a>, bool)>,
    max_attempts: i32,
    default_timeout_seconds: i32,
) {
    let mut tx = pool.begin().await.expect("begin definition transaction");
    for (job_type, is_enabled) in jobs {
        upsert_job_definition_tx(
            &mut tx,
            &JobDefinitionUpsert {
                job_type,
                version: 1,
                max_attempts,
                default_timeout_seconds,
                default_priority: 100,
                is_enabled,
            },
        )
        .await
        .expect("register job definition");
    }
    tx.commit().await.expect("commit definitions");
}
