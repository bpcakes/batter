use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use runledger_core::jobs::JobStatus;
use runledger_runtime::config::JobsConfig;
use runledger_runtime::{RuntimeSettlement, RuntimeShutdownBudget, Supervisor};
use sqlx::PgPool;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

#[path = "worker.rs"]
mod worker;

pub(super) fn supervisor_config(worker_id: &str) -> JobsConfig {
    JobsConfig {
        claim_batch_size: 4,
        lease_ttl_seconds: 10,
        max_global_concurrency: 4,
        reaper_interval: Duration::from_millis(50),
        schedule_poll_interval: Duration::from_millis(50),
        ..worker::worker_config(worker_id)
    }
}

pub(super) async fn assert_processed_once(
    pool: &PgPool,
    id: Uuid,
    runs: &AtomicUsize,
    supervisor: Supervisor,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let job = worker::persisted_job(pool, id).await;
        if job.status == JobStatus::Succeeded {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job {id} with status {:?}",
            job.status
        );
        sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let budget = RuntimeShutdownBudget::new(Duration::from_secs(10), Duration::from_secs(1))
        .expect("valid shutdown budget");
    assert!(
        matches!(
            supervisor.shutdown_report(budget).await.classify(),
            RuntimeSettlement::Clean(_)
        ),
        "supervisor should shut down cleanly"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}
