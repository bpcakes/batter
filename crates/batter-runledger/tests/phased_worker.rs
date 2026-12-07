//! A real [`PhasedJob`] under the native worker, against the Docker-provisioned
//! PostgreSQL 18 of `runledger-test-support`: a work phase the adapter
//! interrupts (a panic, or a pending future destroyed at its deadline) reaches
//! the native callback-interruption history and the conservative stop
//! classification, exactly like a native handler panic or timeout; a work
//! phase that returned an error does not. The durable outcome is the
//! application's `failed` classification in every case.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use batter_runledger::{JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler};
use runledger_core::{
    jobs::{JobCompletion, JobFailure, JobStage, JobStatus, JobType},
    prelude::async_trait,
};
use runledger_postgres::jobs::{
    JobDefinitionUpsert, JobEnqueue, enqueue_job, get_job_by_id, upsert_job_definition_tx,
};
use runledger_runtime::{
    RuntimeSettlement, RuntimeShutdownBudget, RuntimeShutdownFailure, RuntimeShutdownSignal,
    Supervisor, config::JobsConfig, registry::JobRegistry,
};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use std::{future::pending, time::Duration};
use tokio::time::{Instant, sleep};

const JOB_TYPE: JobType<'static> = JobType::new("test.phased_worker");
// The work phase ends one reserve before the two-second native deadline.
const NATIVE_TIMEOUT_SECONDS: i32 = 2;
const RESERVE: Duration = Duration::from_secs(1);
const FAILED_CODE: &str = "test.phases_failed";
// Deadlock guards, not timing assertions.
const OUTCOME_GUARD: Duration = Duration::from_secs(20);
const REPORT_GUARD: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Work {
    Panic,
    Pending,
    Error,
}

struct Phases(Work);

#[async_trait]
impl PhasedJobHandler for Phases {
    type Output = ();
    type Error = &'static str;
    fn job_type(&self) -> JobType<'static> {
        JOB_TYPE
    }
    async fn work(&self, _: JobWork<'_>, _: Value) -> Result<(), &'static str> {
        match self.0 {
            Work::Panic => panic!("work phase panic"),
            Work::Pending => pending().await,
            Work::Error => Err("work phase error"),
        }
    }
    async fn finalize(
        &self,
        _: JobFinalization<'_, (), &'static str>,
    ) -> Result<JobCompletion, &'static str> {
        Ok(JobCompletion::success())
    }
    fn failed(&self, _: PhasedJobFailure<(), &'static str>) -> JobFailure {
        JobFailure::terminal(FAILED_CODE, "The work phase failed.")
    }
}

fn config() -> JobsConfig {
    JobsConfig {
        worker_id: "phased-worker".to_owned(),
        poll_interval: Duration::from_millis(25),
        claim_batch_size: 1,
        // Heartbeats stay out of the short invocation.
        lease_ttl_seconds: 60,
        max_global_concurrency: 1,
        reaper_interval: Duration::from_secs(1),
        schedule_poll_interval: Duration::from_secs(1),
        reaper_retry_delay_ms: 1_000,
    }
}

/// Run one job to its durable outcome before any stop is requested, then stop
/// and classify. Returns the stop classification.
async fn run_one_job_then_stop(work: Work) -> RuntimeSettlement {
    let (pool, database) = setup_ephemeral_pool("batter_phased_worker", 4).await;
    let mut tx = pool.begin().await.unwrap();
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JOB_TYPE,
            version: 1,
            max_attempts: 1,
            default_timeout_seconds: NATIVE_TIMEOUT_SECONDS,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let job = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JOB_TYPE,
            organization_id: None,
            payload: &json!({}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(JobStage::Queued),
        },
    )
    .await
    .unwrap();
    let mut registry = JobRegistry::new();
    registry.register(PhasedJob::new(Phases(work), RESERVE).unwrap());
    let supervisor = Supervisor::builder(&pool, config())
        .unwrap()
        .with_registry(registry)
        .disable_scheduler()
        .disable_reaper()
        .build()
        .unwrap();
    let shutdown = supervisor.shutdown_handle();
    let driver = tokio::spawn(supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::pending(),
        RuntimeShutdownBudget::new(Duration::from_secs(10), Duration::from_secs(5)).unwrap(),
    ));

    // The interruption, if any, is history from before the stop request.
    let guard = Instant::now() + OUTCOME_GUARD;
    let record = loop {
        let record = get_job_by_id(&pool, None, job).await.unwrap().unwrap();
        if record.status == JobStatus::DeadLettered {
            break record;
        }
        assert!(Instant::now() < guard, "job reached no durable outcome");
        sleep(Duration::from_millis(25)).await;
    };
    // The application's classification, not the worker's panic or timeout code.
    assert_eq!(record.last_error_code.as_deref(), Some(FAILED_CODE));

    shutdown.request_shutdown();
    let report = tokio::time::timeout(REPORT_GUARD, driver)
        .await
        .expect("bounded stop")
        .expect("stop driver joined");
    teardown_ephemeral_pool(pool, database).await;
    assert!(report.unjoined().is_empty());
    assert!(report.callback_failures().is_empty(), "nothing during stop");
    report.classify()
}

fn assert_one_earlier_interruption(settlement: RuntimeSettlement) {
    assert_eq!(settlement.report().prior_callback_interruptions(), 1);
    let RuntimeSettlement::Unsettled(unsettled) = settlement else {
        panic!("cleanup must be denied: {settlement:?}");
    };
    assert!(matches!(
        unsettled.failure(),
        RuntimeShutdownFailure::EarlierCallbackInterruptions { count: 1 }
    ));
}

#[tokio::test]
async fn work_phase_panic_denies_dependency_cleanup() {
    assert_one_earlier_interruption(run_one_job_then_stop(Work::Panic).await);
}

#[tokio::test]
async fn work_phase_deadline_drop_denies_dependency_cleanup() {
    assert_one_earlier_interruption(run_one_job_then_stop(Work::Pending).await);
}

#[tokio::test]
async fn work_phase_returned_error_permits_dependency_cleanup() {
    let settlement = run_one_job_then_stop(Work::Error).await;
    assert_eq!(settlement.report().prior_callback_interruptions(), 0);
    assert!(
        matches!(settlement, RuntimeSettlement::Clean(_)),
        "{settlement:?}"
    );
}
