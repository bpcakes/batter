//! Native Runledger initialization under managed process ownership.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{
        ManagedDisposition, ManagedSettlement, Readiness, ShutdownBudget, ShutdownOutcome,
        Supervisor,
    },
    operation::OperationContext,
};
use batter_runledger::{
    NativeReport,
    low_level::{register_assuming_owned_callbacks, register_in_assuming_owned_callbacks},
    register, register_in,
};
use runledger_runtime::{config::JobsConfig, registry::JobRegistry};
use sqlx::postgres::PgPoolOptions;
use std::{
    ops::{Deref, DerefMut},
    time::Duration,
};

fn process() -> Supervisor {
    let second = Duration::from_secs(1);
    Supervisor::new(
        ShutdownBudget::new(
            second,
            second,
            second,
            CleanupBudget::new(second, second, second).unwrap(),
        )
        .unwrap(),
    )
}

struct ProcessWrapper(Supervisor);
impl Deref for ProcessWrapper {
    type Target = Supervisor;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for ProcessWrapper {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
fn context() -> OperationContext {
    batter_core::operation::OperationOwner::new(Duration::from_secs(3))
        .unwrap()
        .into_context()
}

fn config() -> JobsConfig {
    JobsConfig {
        worker_id: "adapter-test".into(),
        poll_interval: Duration::from_millis(50),
        claim_batch_size: 1,
        lease_ttl_seconds: 30,
        max_global_concurrency: 1,
        reaper_interval: Duration::from_secs(1),
        schedule_poll_interval: Duration::from_secs(1),
        reaper_retry_delay_ms: 100,
    }
}

#[tokio::test(start_paused = true)]
async fn native_local_initialization_requires_no_database_or_durable_witness() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap();
    pool.close().await;
    let mut process = process();
    let prepared = runledger_runtime::Supervisor::builder(&pool, config())
        .unwrap()
        .with_registry(JobRegistry::new())
        .disable_scheduler()
        .disable_reaper()
        .prepare()
        .unwrap();
    register(&mut process, "native", context(), prepared).unwrap();
    let pending = process.start_unapproved();
    assert_eq!(pending.status().readiness(), Readiness::Starting);
    let running = pending.approve_readiness();
    running.status().wait_ready().await.unwrap();
    let report = running.shutdown().await.unwrap();
    assert!(report.is_success(), "{report}");
    let native = report.managed[0]
        .outcome
        .settlement
        .as_ref()
        .unwrap()
        .downcast_ref::<NativeReport>()
        .unwrap();
    assert_eq!(native.native().loops().len(), 2);
    assert!(native.disposition().allows_dependency_cleanup());
}

#[tokio::test(start_paused = true)]
async fn protected_startup_owns_native_local_initialization_and_settlement() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap();
    pool.close().await;
    let prepared = runledger_runtime::Supervisor::builder(&pool, config())
        .unwrap()
        .with_registry(JobRegistry::new())
        .disable_scheduler()
        .disable_reaper()
        .prepare()
        .unwrap();
    let starting = batter_core::startup::Startup::scoped(
        process(),
        context(),
        CleanupBudget::new(
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap(),
        move |scope| {
            Box::pin(async move {
                register_in(scope, "native", context(), prepared)?;
                Ok::<(), batter_core::RegistrationError>(())
            })
        },
    )
    .start();
    let running = starting.finish().await.unwrap();
    running.status().wait_ready().await.unwrap();
    let report = running.shutdown().await.unwrap();
    assert!(report.is_success(), "{report}");
    let native = report.managed[0]
        .outcome
        .settlement
        .as_ref()
        .unwrap()
        .downcast_ref::<NativeReport>()
        .unwrap();
    assert_eq!(native.native().loops().len(), 2);
    assert!(native.disposition().allows_dependency_cleanup());
}

#[tokio::test(start_paused = true)]
async fn rejected_registration_and_unstarted_drop_never_build_native_work() {
    let _: fn(
        &mut Supervisor,
        &'static str,
        OperationContext,
        runledger_runtime::PreparedSupervisor,
    ) -> Result<(), batter_core::RegistrationError> = register;
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap();
    pool.close().await;
    tokio::task::yield_now().await;
    let runtime = tokio::runtime::Handle::current();
    let before = runtime.metrics().num_alive_tasks();
    let prepare = move || {
        runledger_runtime::Supervisor::builder(&pool, config())
            .unwrap()
            .with_registry(JobRegistry::new())
            .prepare()
            .unwrap()
    };
    let mut wrapped = ProcessWrapper(process());
    assert!(register(&mut wrapped, "", context(), prepare()).is_err());
    let mut process = process();
    register(&mut process, "native", context(), prepare()).unwrap();
    assert!(register(&mut process, "native", context(), prepare()).is_err());
    tokio::task::yield_now().await;
    assert_eq!(runtime.metrics().num_alive_tasks(), before);
    drop(process);
    tokio::task::yield_now().await;
    assert_eq!(runtime.metrics().num_alive_tasks(), before);
}

#[tokio::test(start_paused = true)]
async fn native_validation_failure_keeps_original_error_and_runs_dependency_cleanup() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap();
    let mut process = process();
    let closed = pool.clone();
    process
        .on_cleanup("pool", move || async move {
            closed.close().await;
            Ok(())
        })
        .unwrap();
    let building = pool.clone();
    let second = Duration::from_secs(1);
    let starting = batter_core::startup::Startup::new(
        process,
        context(),
        CleanupBudget::new(second, second, second).unwrap(),
        move |scope| {
            Box::pin(async move {
                let prepared =
                    runledger_runtime::Supervisor::builder(&building, config())?.prepare()?;
                register(scope.supervisor(), "native", context(), prepared)?;
                Ok::<(), batter_core::BoxError>(())
            })
        },
    )
    .start();
    let error = match starting.finish().await {
        Ok(running) => {
            assert!(running.shutdown().await.unwrap().is_success());
            panic!("invalid native configuration accepted")
        }
        Err(error) => error,
    };
    let batter_core::startup::StartupError::Failed(report) = error else {
        panic!("startup report missing")
    };
    let batter_core::startup::StartupCause::Failed(error) = &report.cause else {
        panic!("native cause missing")
    };
    assert!(matches!(
        error.downcast_ref::<runledger_runtime::RuntimeError>(),
        Some(runledger_runtime::RuntimeError::MissingRegistry { .. })
    ));
    assert!(pool.is_closed());
    assert!(report.cleanup.is_success());
}

#[tokio::test(start_paused = true)]
async fn assumed_owned_callbacks_registration_stays_inert_validated_and_clean_without_interruptions()
 {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap();
    pool.close().await;
    tokio::task::yield_now().await;
    let runtime = tokio::runtime::Handle::current();
    let before = runtime.metrics().num_alive_tasks();
    let prepare = move || {
        runledger_runtime::Supervisor::builder(&pool, config())
            .unwrap()
            .with_registry(JobRegistry::new())
            .disable_scheduler()
            .disable_reaper()
            .prepare()
            .unwrap()
    };

    let mut invalid = process();
    assert!(register_assuming_owned_callbacks(&mut invalid, "", context(), prepare()).is_err());
    tokio::task::yield_now().await;
    assert_eq!(runtime.metrics().num_alive_tasks(), before);

    let starting = batter_core::startup::Startup::protected(
        process(),
        context(),
        CleanupBudget::new(
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap(),
        async move |scope| {
            let connect: sqlx::postgres::PgConnectOptions =
                "postgres://app:unused@127.0.0.1:1/unused"
                    .parse()
                    .map_err(batter_core::startup::ApplicationError::from)?;
            let profile = batter_runledger::PgSessionProfile::new(
                "app",
                "app",
                vec!["public".into()],
                batter_runledger::PgSessionTimeouts::disabled(),
            )
            .map_err(batter_core::startup::ApplicationError::from)?;
            let profiled = batter_sqlx::pool_in(
                scope.reserve_cleanup("postgres.pool")?,
                PgPoolOptions::new().max_connections(1),
                connect,
                profile,
            )
            .map_err(batter_core::startup::ApplicationError::from)?;
            let database = batter_runledger::RunledgerDatabase::from_profiled(profiled)
                .map_err(batter_core::startup::ApplicationError::from)?;
            let lazy_pool = database.pool().clone();
            let prepared = runledger_runtime::Supervisor::builder(&lazy_pool, config())
                .map_err(batter_core::startup::ApplicationError::from)?
                .with_registry(JobRegistry::new())
                .disable_scheduler()
                .disable_reaper()
                .prepare()
                .map_err(batter_core::startup::ApplicationError::from)?;
            register_in_assuming_owned_callbacks(scope, "native", context(), prepared)?;
            Ok::<sqlx::PgPool, batter_core::startup::ApplicationError>(lazy_pool)
        },
    )
    .start();
    let (running, lazy_pool) = starting.finish_with_output().await.unwrap();
    running.status().wait_ready().await.unwrap();
    assert!(!lazy_pool.is_closed());
    let ShutdownOutcome::Clean(success) = running.shutdown_outcome().await else {
        panic!("interruption-free stop must remain ShutdownOutcome::Clean");
    };
    assert!(lazy_pool.is_closed());
    assert_eq!(success.report().cleanup.records.len(), 1);
    assert_eq!(success.report().cleanup.records[0].name, "postgres.pool");
    let native = success.report().managed[0]
        .outcome
        .settlement
        .as_ref()
        .unwrap()
        .downcast_ref::<NativeReport>()
        .unwrap();
    assert_eq!(native.disposition(), ManagedDisposition::Clean);
    assert_eq!(
        <NativeReport as ManagedSettlement>::disposition(native),
        ManagedDisposition::Clean
    );
}

#[test]
fn managed_registration_rejects_independent_stop_clocks_before_starting_native_work() {
    fn paused() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
    }
    let native = paused();
    let parent = paused();
    let pool = native.block_on(async {
        PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
            .unwrap()
    });
    for assume_owned in [true, false] {
        let prepared = native.block_on(async {
            runledger_runtime::Supervisor::builder(&pool, config())
                .unwrap()
                .with_registry(JobRegistry::new())
                .prepare()
                .unwrap()
        });
        parent.block_on(async {
            tokio::time::advance(Duration::from_secs(100)).await;
            let mut supervisor = process();
            if assume_owned {
                register_assuming_owned_callbacks(&mut supervisor, "native", context(), prepared)
                    .unwrap();
            } else {
                register(&mut supervisor, "native", context(), prepared).unwrap();
            }
            let report = supervisor.run_until(std::future::pending()).await;
            let batter_core::lifecycle::ManagedInitialization::Rejected(error) =
                &report.managed[0].outcome.initialization
            else {
                panic!("native startup must reject incomparable clocks")
            };
            assert!(matches!(
                error.downcast_ref::<runledger_runtime::RuntimeError>(),
                Some(runledger_runtime::RuntimeError::IncompatibleShutdownClocks)
            ));
            assert!(report.managed[0].outcome.settlement.is_none());
        });
    }
}
