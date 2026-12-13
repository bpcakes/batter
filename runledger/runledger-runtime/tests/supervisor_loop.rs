#[path = "support/jobs.rs"]
mod test_jobs;
use test_jobs::{queued_job, register_jobs};

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use runledger_core::jobs::{JobCompletion, JobContext, JobFailure, JobStatus, JobType};
use runledger_postgres::jobs::{enqueue_job, get_job_by_id};
use runledger_runtime::Supervisor;
use runledger_runtime::config::JobsConfig;
use runledger_runtime::registry::{JobHandler, JobRegistry};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use runledger_test_support::{
    setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool, teardown_ephemeral_pool,
};

const SUPERVISOR_TEST_JOB: &str = "jobs.test.supervisor";

struct CountingHandler {
    runs: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl JobHandler for CountingHandler {
    fn job_type(&self) -> JobType<'static> {
        JobType::new(SUPERVISOR_TEST_JOB)
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(JobCompletion::success())
    }
}

fn test_config() -> JobsConfig {
    JobsConfig {
        worker_id: "supervisor-test-worker".to_string(),
        poll_interval: Duration::from_millis(25),
        claim_batch_size: 4,
        lease_ttl_seconds: 10,
        max_global_concurrency: 4,
        reaper_interval: Duration::from_millis(50),
        schedule_poll_interval: Duration::from_millis(50),
        reaper_retry_delay_ms: 1_000,
    }
}

#[tokio::test]
async fn supervisor_processes_job_and_shuts_down() {
    let (pool, database) = setup_ephemeral_pool("runtime_supervisor_job", 8).await;

    register_jobs(&pool, &[JobType::new(SUPERVISOR_TEST_JOB)], 1, 30).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(CountingHandler {
        runs: Arc::clone(&runs),
    });

    let supervisor = Supervisor::builder(&pool, test_config())
        .expect("supervisor builder has runtime")
        .with_registry(registry)
        .build()
        .expect("supervisor should build");
    let job_id = enqueue_job(
        &pool,
        &queued_job(JobType::new(SUPERVISOR_TEST_JOB), &json!({})),
    )
    .await
    .expect("enqueue supervisor test job");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let job = get_job_by_id(&pool, None, job_id)
            .await
            .expect("load job by id")
            .expect("job should exist");
        if job.status == JobStatus::Succeeded {
            break;
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for supervisor test job; last status was {:?}",
            job.status
        );
        sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let budget = runledger_runtime::RuntimeShutdownBudget::new(
        Duration::from_secs(10),
        Duration::from_secs(1),
    )
    .expect("valid shutdown budget");
    assert!(
        matches!(
            supervisor.shutdown_report(budget).await.classify(),
            runledger_runtime::RuntimeSettlement::Clean(_)
        ),
        "supervisor should shut down cleanly"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[path = "supervisor_loop/settlement.rs"]
mod settlement;

#[path = "supervisor_loop/completed_handlers.rs"]
mod completed_handlers;
