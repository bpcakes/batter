use std::time::Duration;

use runledger_postgres::jobs::{JobQueueRecord, get_job_by_id};
use sqlx::PgPool;
use uuid::Uuid;

use super::JobsConfig;

pub(super) fn worker_config(worker_id: &str) -> JobsConfig {
    JobsConfig {
        worker_id: worker_id.to_owned(),
        poll_interval: Duration::from_millis(25),
        claim_batch_size: 1,
        lease_ttl_seconds: 30,
        max_global_concurrency: 1,
        reaper_interval: Duration::from_secs(30),
        schedule_poll_interval: Duration::from_secs(30),
        reaper_retry_delay_ms: 1_000,
    }
}

pub(super) async fn persisted_job(pool: &PgPool, id: Uuid) -> JobQueueRecord {
    get_job_by_id(pool, None, id)
        .await
        .unwrap_or_else(|error| panic!("load job {id}: {error}"))
        .unwrap_or_else(|| panic!("missing job {id}"))
}
