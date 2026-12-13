use runledger_core::jobs::JobType;
use sqlx::PgPool;

pub use self::query_error::query_error_code;

#[path = "support/job_definition.rs"]
mod job_definition;
#[path = "support/query_error.rs"]
mod query_error;

pub async fn register_job_definition(pool: &PgPool, job_type: JobType<'static>) {
    job_definition::register_jobs(pool, &[job_type], 3, 60).await;
}
