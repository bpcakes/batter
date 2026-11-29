//! Live PostgreSQL regressions for clean stops after earlier Runledger callback
//! interruptions: conservative default skip versus root callback-ownership opt-in.
#![deny(unused_must_use)]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use batter_core::{
    cleanup::{CleanupBudget, CleanupOutcome, SkipReason},
    lifecycle::{ShutdownBudget, ShutdownFailure, ShutdownHandle, ShutdownOutcome, Supervisor},
    operation::OperationOwner,
    periodic::{PeriodicPolicy, PeriodicShutdown, PeriodicStartup, register_periodic_in},
    startup::{ApplicationError, Startup},
};
use batter_runledger::{
    NativeReport, PgSessionProfile, PgSessionTimeouts, RunledgerDatabase,
    low_level::register_in_assuming_owned_callbacks,
    native::{
        core::{
            jobs::{JobCompletion, JobContext, JobFailure, JobHandler, JobStage, JobType},
            prelude::async_trait,
        },
        postgres::{
            jobs::{JobEnqueue, enqueue_job},
            migrate_after_idempotency_cutover,
        },
        runtime::{
            RuntimeSettlement, RuntimeShutdownFailure, RuntimeShutdownSettlement,
            Supervisor as NativeSupervisor, catalog::JobCatalog, config::JobsConfig,
        },
        test_support::create_ephemeral_database,
    },
    register_in,
};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{
    future::pending,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

const JOB_TYPE: JobType<'static> = JobType::new("adapter.earlier_interruptions");

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegistrationMode {
    Conservative,
    AssumeOwnedCallbacks,
}

enum HandlerBehavior {
    HangFirstThenSucceed,
    WaitThenPanic(Arc<Notify>),
    RequestStopAndPanic(Arc<OnceLock<ShutdownHandle>>),
}

struct ScriptedHandler {
    started: Arc<Notify>,
    completed: Arc<Notify>,
    invocations: Arc<AtomicUsize>,
    behavior: HandlerBehavior,
}

#[async_trait]
impl JobHandler for ScriptedHandler {
    fn job_type(&self) -> JobType<'static> {
        JOB_TYPE
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        let index = self.invocations.fetch_add(1, Ordering::SeqCst);
        self.started.notify_waiters();
        match &self.behavior {
            HandlerBehavior::HangFirstThenSucceed => {
                if index == 0 {
                    pending::<()>().await;
                }
                self.completed.notify_waiters();
                Ok(JobCompletion::success())
            }
            HandlerBehavior::WaitThenPanic(release) => {
                release.notified().await;
                panic!("stop-time handler panic");
            }
            HandlerBehavior::RequestStopAndPanic(shutdown) => {
                shutdown.get().unwrap().request();
                panic!("same-poll stop and handler panic");
            }
        }
    }
}

fn cleanup_budget() -> CleanupBudget {
    CleanupBudget::new(
        Duration::from_secs(5),
        Duration::from_secs(5),
        Duration::from_secs(1),
    )
    .unwrap()
}

fn shutdown_budget(drain: Duration) -> ShutdownBudget {
    ShutdownBudget::new(
        drain,
        Duration::from_secs(2),
        Duration::from_secs(1),
        cleanup_budget(),
    )
    .unwrap()
}

fn jobs_config() -> JobsConfig {
    JobsConfig {
        worker_id: "earlier-interruption-worker".to_owned(),
        poll_interval: Duration::from_millis(25),
        claim_batch_size: 1,
        lease_ttl_seconds: 15,
        // Concurrency 1 makes a second job's execution a strict causal barrier
        // after the first job's timeout recording and slot release.
        max_global_concurrency: 1,
        reaper_interval: Duration::from_secs(30),
        schedule_poll_interval: Duration::from_secs(30),
        reaper_retry_delay_ms: 1_000,
    }
}

async fn enqueue(pool: &sqlx::PgPool, timeout_seconds: i32) {
    enqueue_job(
        pool,
        &JobEnqueue {
            job_type: JOB_TYPE,
            organization_id: None,
            payload: &json!({}),
            priority: None,
            max_attempts: Some(1),
            timeout_seconds: Some(timeout_seconds),
            next_run_at: None,
            idempotency_key: None,
            stage: Some(JobStage::Queued),
        },
    )
    .await
    .unwrap();
}

#[derive(Default)]
struct WorkerExtras {
    drain_observed: Option<Arc<Notify>>,
    periodic_support: bool,
}

async fn start_worker(
    url: String,
    drain: Duration,
    handler: ScriptedHandler,
    mode: RegistrationMode,
    extras: WorkerExtras,
) -> (batter_core::lifecycle::RunningSupervisor, sqlx::PgPool) {
    let starting = Startup::protected(
        Supervisor::new(shutdown_budget(drain)),
        OperationOwner::new(Duration::from_secs(30))
            .unwrap()
            .into_context(),
        cleanup_budget(),
        async move |scope| {
            let connect: PgConnectOptions = url.parse().map_err(ApplicationError::from)?;
            let login = connect.get_username().to_owned();
            let timeouts = PgSessionTimeouts::new(
                Duration::from_secs(10),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(30),
            )
            .map_err(ApplicationError::from)?;
            let profile = PgSessionProfile::new(&login, &login, vec!["public".into()], timeouts)
                .map_err(ApplicationError::from)?;
            let profiled = batter_sqlx::pool_in(
                scope.reserve_cleanup("postgres.pool")?,
                PgPoolOptions::new().max_connections(4),
                connect,
                profile,
            )
            .map_err(ApplicationError::from)?;
            let database =
                RunledgerDatabase::from_profiled(profiled).map_err(ApplicationError::from)?;
            migrate_after_idempotency_cutover(&database)
                .await
                .map_err(ApplicationError::from)?;
            let pool = database.pool().clone();
            let catalog = JobCatalog::new().handler(handler);
            catalog
                .sync_definitions(&pool)
                .await
                .map_err(ApplicationError::from)?;
            let prepared = NativeSupervisor::builder(&pool, jobs_config())
                .map_err(ApplicationError::from)?
                .with_catalog(&catalog)
                .disable_scheduler()
                .disable_reaper()
                .disable_intent_promoter()
                .prepare()
                .map_err(ApplicationError::from)?;
            let startup_ctx = OperationOwner::new(Duration::from_secs(5))
                .map_err(ApplicationError::from)?
                .into_context();
            match mode {
                RegistrationMode::Conservative => {
                    register_in(scope, "worker", startup_ctx, prepared)?;
                }
                RegistrationMode::AssumeOwnedCallbacks => {
                    register_in_assuming_owned_callbacks(scope, "worker", startup_ctx, prepared)?;
                }
            }
            if extras.periodic_support {
                let policy = PeriodicPolicy::new(
                    Duration::from_millis(200),
                    Duration::from_millis(50),
                    PeriodicStartup::immediate(),
                    PeriodicShutdown::SupportThroughDrain,
                )
                .map_err(ApplicationError::from)?;
                let _reader = register_periodic_in(scope, "quota.expiry", policy, |_| async {
                    Ok::<(), batter_core::periodic::PeriodicFailure<std::io::Error>>(())
                })?;
            }
            if let Some(observed) = extras.drain_observed {
                scope
                    .registration()
                    .register("drain.probe", move |startup| async move {
                        let shutdown = startup.acknowledge_started();
                        shutdown.draining().await;
                        observed.notify_waiters();
                        Ok::<_, batter_core::BoxError>(shutdown.stopped())
                    })?;
            }
            Ok::<sqlx::PgPool, ApplicationError>(pool)
        },
    )
    .start();

    let (running, pool) = starting.finish_with_output().await.unwrap();
    running.status().wait_ready().await.unwrap();
    (running, pool)
}

async fn assert_conservative_skipped(outcome: ShutdownOutcome, pool: &sqlx::PgPool) {
    let ShutdownOutcome::CleanupSkippedAfterEarlierInterruptions(skipped) = outcome else {
        panic!("conservative register_in must skip cleanup and classify it: {outcome:?}");
    };
    assert_eq!(skipped.count().get(), 1);
    assert!(
        !pool.is_closed(),
        "conservative path must not close the pool"
    );
    assert!(skipped.report().cleanup.records.is_empty());
    assert_eq!(skipped.report().cleanup.skipped.len(), 1);
    assert_eq!(skipped.report().cleanup.skipped[0].name, "postgres.pool");
    assert_eq!(
        skipped.report().cleanup.skipped[0].reason,
        SkipReason::UnsafeTaskExit
    );
    let native = skipped.report().managed[0]
        .outcome
        .settlement
        .as_ref()
        .unwrap()
        .downcast_ref::<NativeReport>()
        .unwrap();
    assert!(matches!(
        native.settlement(),
        RuntimeSettlement::Unsettled(_)
    ));
    pool.close().await;
}

async fn assert_assumed_cleaned(outcome: ShutdownOutcome, pool: &sqlx::PgPool) {
    let ShutdownOutcome::CleanedUpAfterEarlierInterruptions(cleaned) = outcome else {
        panic!("assumed callback ownership must close the pool and classify it: {outcome:?}");
    };
    assert_eq!(cleaned.count().get(), 1);
    assert!(cleaned.report().cleanup.skipped.is_empty());
    assert_eq!(cleaned.report().cleanup.records.len(), 1);
    assert_eq!(cleaned.report().cleanup.records[0].name, "postgres.pool");
    assert_eq!(
        cleaned.report().cleanup.records[0].outcome,
        CleanupOutcome::Succeeded
    );
    assert!(pool.is_closed());
    assert_eq!(pool.size(), 0);
    assert!(matches!(pool.acquire().await, Err(sqlx::Error::PoolClosed)));
    let native = cleaned.report().managed[0]
        .outcome
        .settlement
        .as_ref()
        .unwrap()
        .downcast_ref::<NativeReport>()
        .unwrap();
    let RuntimeSettlement::StoppedWithFailures(stopped) = native.settlement() else {
        panic!("expected StoppedWithFailures carrying cleanup permit");
    };
    assert!(matches!(
        stopped.failure(),
        RuntimeShutdownFailure::EarlierCallbackInterruptions { count: 1 }
    ));
}

async fn assert_stop_time_callback_skipped(outcome: ShutdownOutcome, pool: &sqlx::PgPool) {
    let ShutdownOutcome::Failed(ShutdownFailure::Report(report)) = outcome else {
        panic!("callback interrupted during stop must classify as Failed: {outcome:?}");
    };
    assert!(
        !pool.is_closed(),
        "stop-time callback interruption must skip pool close"
    );
    assert!(report.cleanup.records.is_empty());
    assert_eq!(report.cleanup.skipped.len(), 1);
    assert_eq!(report.cleanup.skipped[0].reason, SkipReason::UnsafeTaskExit);

    let native = report.managed[0]
        .outcome
        .settlement
        .as_ref()
        .unwrap()
        .downcast_ref::<NativeReport>()
        .unwrap();
    assert!(matches!(
        native.native().settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert_eq!(native.native().prior_callback_interruptions(), 0);
    assert_eq!(native.native().callback_failures().len(), 1);
    assert_eq!(
        native.native().callback_failures()[0].callback(),
        "job_handler"
    );
    let RuntimeSettlement::Unsettled(unsettled) = native.settlement() else {
        panic!("stop-time callback failure must leave native settlement Unsettled");
    };
    assert!(matches!(
        unsettled.failure(),
        RuntimeShutdownFailure::CallbackInterrupted {
            callback: "job_handler"
        }
    ));
    pool.close().await;
}

async fn run_earlier_timeout_then_clean_stop(mode: RegistrationMode) {
    let ephemeral = create_ephemeral_database("earlier_interruption")
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let completed = Arc::new(Notify::new());
    let handler = ScriptedHandler {
        started: started.clone(),
        completed: completed.clone(),
        invocations: Arc::new(AtomicUsize::new(0)),
        behavior: HandlerBehavior::HangFirstThenSucceed,
    };

    let (running, pool) = start_worker(
        ephemeral.url().to_owned(),
        Duration::from_secs(5),
        handler,
        mode,
        WorkerExtras::default(),
    )
    .await;

    // Enqueue the hanging 1s job first; once it enters `execute`, enqueue the
    // second job. At concurrency 1, the second job cannot run until the worker
    // records the first job's timeout and releases its sole concurrency slot.
    let first_started = started.notified();
    tokio::pin!(first_started);
    first_started.as_mut().enable();
    enqueue(&pool, 1).await;
    tokio::time::timeout(Duration::from_secs(10), first_started)
        .await
        .unwrap();

    let done = completed.notified();
    tokio::pin!(done);
    done.as_mut().enable();
    enqueue(&pool, 10).await;
    tokio::time::timeout(Duration::from_secs(15), done)
        .await
        .unwrap();

    assert!(running.shutdown_checked().await.is_err());
    let outcome = running.wait_outcome().await;

    match mode {
        RegistrationMode::Conservative => assert_conservative_skipped(outcome, &pool).await,
        RegistrationMode::AssumeOwnedCallbacks => assert_assumed_cleaned(outcome, &pool).await,
    }

    ephemeral.teardown().await.unwrap();
}

#[tokio::test]
async fn conservative_register_in_skips_pool_close_and_classifies_clean_stop_after_earlier_timeout()
{
    run_earlier_timeout_then_clean_stop(RegistrationMode::Conservative).await;
}

#[tokio::test]
async fn assumed_owned_callbacks_closes_pool_and_classifies_clean_stop_after_earlier_timeout() {
    run_earlier_timeout_then_clean_stop(RegistrationMode::AssumeOwnedCallbacks).await;
}

#[tokio::test]
async fn conservative_register_in_with_active_periodic_support_escalates_and_fails() {
    let ephemeral = create_ephemeral_database("conservative_periodic_support")
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let completed = Arc::new(Notify::new());
    let handler = ScriptedHandler {
        started: started.clone(),
        completed: completed.clone(),
        invocations: Arc::new(AtomicUsize::new(0)),
        behavior: HandlerBehavior::HangFirstThenSucceed,
    };

    let (running, pool) = start_worker(
        ephemeral.url().to_owned(),
        Duration::from_secs(1),
        handler,
        RegistrationMode::Conservative,
        WorkerExtras {
            drain_observed: None,
            periodic_support: true,
        },
    )
    .await;

    let first_started = started.notified();
    tokio::pin!(first_started);
    first_started.as_mut().enable();
    enqueue(&pool, 1).await;
    tokio::time::timeout(Duration::from_secs(10), first_started)
        .await
        .unwrap();

    let done = completed.notified();
    tokio::pin!(done);
    done.as_mut().enable();
    enqueue(&pool, 10).await;
    tokio::time::timeout(Duration::from_secs(15), done)
        .await
        .unwrap();

    let ShutdownOutcome::Failed(ShutdownFailure::Report(report)) = running.shutdown_outcome().await
    else {
        panic!("active SupportThroughDrain under conservative register_in must escalate and fail");
    };
    assert!(report.forced_cancellation);
    assert!(!pool.is_closed());
    assert_eq!(report.cleanup.skipped.len(), 1);
    assert_eq!(report.cleanup.skipped[0].reason, SkipReason::UnsafeTaskExit);

    pool.close().await;
    ephemeral.teardown().await.unwrap();
}

#[tokio::test]
async fn callback_interrupted_during_stop_still_skips_pool_close_with_assumed_owned_callbacks() {
    let ephemeral = create_ephemeral_database("during_stop_interruption")
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let release_panic = Arc::new(Notify::new());
    let drain_observed = Arc::new(Notify::new());
    let handler = ScriptedHandler {
        started: started.clone(),
        completed: Arc::new(Notify::new()),
        invocations: Arc::new(AtomicUsize::new(0)),
        behavior: HandlerBehavior::WaitThenPanic(release_panic.clone()),
    };

    let (running, pool) = start_worker(
        ephemeral.url().to_owned(),
        Duration::from_secs(10),
        handler,
        RegistrationMode::AssumeOwnedCallbacks,
        WorkerExtras {
            drain_observed: Some(drain_observed.clone()),
            periodic_support: false,
        },
    )
    .await;

    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    enqueue(&pool, 30).await;
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .unwrap();

    let draining = drain_observed.notified();
    tokio::pin!(draining);
    draining.as_mut().enable();
    running.handle().request();
    tokio::time::timeout(Duration::from_secs(5), draining)
        .await
        .unwrap();
    tokio::task::yield_now().await;
    release_panic.notify_waiters();

    let outcome = running.wait_outcome().await;
    assert_stop_time_callback_skipped(outcome, &pool).await;
    ephemeral.teardown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn same_poll_stop_request_and_handler_panic_skips_pool_close_in_both_modes() {
    let ephemeral = create_ephemeral_database("same_poll_stop_panic")
        .await
        .unwrap();
    for mode in [
        RegistrationMode::Conservative,
        RegistrationMode::AssumeOwnedCallbacks,
    ] {
        let shutdown = Arc::new(OnceLock::new());
        let handler = ScriptedHandler {
            started: Arc::new(Notify::new()),
            completed: Arc::new(Notify::new()),
            invocations: Arc::new(AtomicUsize::new(0)),
            behavior: HandlerBehavior::RequestStopAndPanic(shutdown.clone()),
        };
        let (running, pool) = start_worker(
            ephemeral.url().to_owned(),
            Duration::from_secs(10),
            handler,
            mode,
            WorkerExtras::default(),
        )
        .await;
        assert!(shutdown.set(running.handle()).is_ok());
        enqueue(&pool, 30).await;

        let outcome = tokio::time::timeout(Duration::from_secs(15), running.wait_outcome())
            .await
            .unwrap();
        assert_stop_time_callback_skipped(outcome, &pool).await;
    }
    ephemeral.teardown().await.unwrap();
}
