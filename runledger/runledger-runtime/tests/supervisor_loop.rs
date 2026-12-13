#[path = "support/counting.rs"]
mod counting;
use counting::CountingHandler;

#[path = "support/supervisor.rs"]
mod supervisor_fixture;
use supervisor_fixture::{assert_processed_once, supervisor_config};

#[path = "support/jobs.rs"]
mod test_jobs;
use test_jobs::{queued_job, register_jobs};

use std::sync::Arc;
use std::time::Duration;

use runledger_core::jobs::{JobCompletion, JobContext, JobFailure, JobStatus, JobType};
use runledger_postgres::jobs::{enqueue_job, get_job_by_id};
use runledger_runtime::Supervisor;
use runledger_runtime::config::JobsConfig;
use runledger_runtime::registry::{JobHandler, JobRegistry};
use serde_json::{Value, json};

use runledger_test_support::{
    setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool, teardown_ephemeral_pool,
};

const SUPERVISOR_TEST_JOB: &str = "jobs.test.supervisor";

fn test_config() -> JobsConfig {
    supervisor_config("supervisor-test-worker")
}

#[tokio::test]
async fn supervisor_processes_job_and_shuts_down() {
    let (pool, database) = setup_ephemeral_pool("runtime_supervisor_job", 8).await;

    register_jobs(&pool, &[JobType::new(SUPERVISOR_TEST_JOB)], 1, 30).await;

    let handler = CountingHandler::new(JobType::new(SUPERVISOR_TEST_JOB));
    let runs = Arc::clone(&handler.runs);
    let mut registry = JobRegistry::new();
    registry.register(handler);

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

    assert_processed_once(&pool, job_id, &runs, supervisor).await;

    teardown_ephemeral_pool(pool, database).await;
}

#[path = "supervisor_loop/settlement.rs"]
mod settlement;

#[path = "supervisor_loop/completed_handlers.rs"]
mod completed_handlers;
