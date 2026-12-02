use super::{INTENT_PROMOTER_TASK, REAPER_TASK, SCHEDULER_TASK, Supervisor, WORKER_TASK};
use crate::shutdown::{CapturedClock, ShutdownHandle};
use crate::{
    config::{IntentPromoterConfig, JobsConfig},
    observer::{JobLifecycleObserver, JobLifecycleObservers},
    registry::JobRegistry,
    scheduler::run_scheduler_loop_initialized,
    shutdown::ShutdownSignal,
    task_group::TaskGroup,
};
use std::sync::Arc;

/// Enclosing-clock shutdown capability minted only after
/// [`PreparedSupervisor::start_with_enclosing_clock`] verifies that the native
/// and enclosing runtimes share a comparable Tokio clock domain.
///
/// # Caller obligations
///
/// Every instant passed to [`Self::request_shutdown_since`] must be sampled on
/// the clock domain validated at [`PreparedSupervisor::start_with_enclosing_clock`],
/// even when forwarded from another thread. When paired with
/// [`crate::low_level::classify_assuming_owned_callbacks`], forward the final
/// enclosing stop instant before classifying the report.
///
/// Migration: `SupervisorShutdown::request_shutdown_since` moved to
/// [`Self::request_shutdown_since`], obtainable only from
/// [`PreparedSupervisor::start_with_enclosing_clock`].
///
/// ```compile_fail,E0451
/// fn forge() -> runledger_runtime::EnclosingSupervisorShutdown {
///     runledger_runtime::EnclosingSupervisorShutdown {
///         handle: panic!("cannot forge enclosing clock capability"),
///     }
/// }
/// ```
#[derive(Clone)]
#[must_use = "retain the enclosing shutdown handle to forward parent stop timestamps"]
pub struct EnclosingSupervisorShutdown {
    handle: ShutdownHandle,
}

impl EnclosingSupervisorShutdown {
    /// Request shutdown using an enclosing owner's already-started stop clock.
    ///
    /// Returns the earliest known native/enclosing timestamp so the enclosing
    /// owner can tighten its own deadline after a previously recorded native stop.
    /// The first native cause remains authoritative. Earlier enclosing timestamps
    /// tighten active phase deadlines in [`Supervisor::run_until_shutdown_report`];
    /// repeated later requests cannot restart that allowance. Supply an instant in
    /// the clock domain validated by [`PreparedSupervisor::start_with_enclosing_clock`],
    /// even when calling from another thread.
    ///
    /// Migration: replaces `SupervisorShutdown::request_shutdown_since`; obtain
    /// this capability from [`PreparedSupervisor::start_with_enclosing_clock`].
    ///
    /// ```no_run
    /// # async fn stop(handle: runledger_runtime::EnclosingSupervisorShutdown) {
    /// let started = tokio::time::Instant::now();
    /// handle.request_shutdown_since(started);
    /// handle.requested().await;
    /// # }
    /// ```
    pub fn request_shutdown_since(&self, started: tokio::time::Instant) -> tokio::time::Instant {
        self.handle.request_since(started)
    }

    /// Observe the first native stop request independently of full settlement.
    /// Cancelling this borrowed waiter does not request or cancel shutdown.
    pub async fn requested(&self) {
        self.handle.requested().await;
    }

    /// Returns whether shutdown has been requested.
    #[must_use]
    pub fn is_shutdown_requested(&self) -> bool {
        self.handle.is_requested()
    }
}

/// Owned, validated native configuration with no started tasks or database work.
/// Construct with [`super::SupervisorBuilder::prepare`] and transfer it to the
/// owner that will start and drive the runtime. Dropping this value never starts
/// work. Application-owned handler constructors and destructors retain their own
/// side effects; preparation does not execute handlers or observer callbacks.
///
/// ```no_run
/// # async fn example(pool: runledger_postgres::DbPool, config: runledger_runtime::config::JobsConfig) -> Result<(), runledger_runtime::RuntimeError> {
/// use runledger_runtime::{Supervisor, RuntimeShutdownBudget, registry::JobRegistry};
/// use std::time::Duration;
/// let prepared = Supervisor::builder(&pool, config)?
///     .with_registry(JobRegistry::new()).prepare()?;
/// // No loops have started. Ownership can be transferred here.
/// let native = prepared.start();
/// let budget = RuntimeShutdownBudget::new(Duration::from_secs(5), Duration::from_secs(1))?;
/// let report = native.shutdown_report(budget).await;
/// assert!(matches!(report.classify(), runledger_runtime::RuntimeSettlement::Clean(_)));
/// # Ok(()) }
/// ```
#[must_use = "preparation starts no work; transfer it to its owner or explicitly start it"]
pub struct PreparedSupervisor {
    pub(super) pool: runledger_postgres::DbPool,
    pub(super) clock: CapturedClock,
    pub(super) registry: JobRegistry,
    pub(super) config: JobsConfig,
    pub(super) observers: Vec<Arc<dyn JobLifecycleObserver>>,
    pub(super) worker_enabled: bool,
    pub(super) intent_promoter_enabled: bool,
    pub(super) intent_promoter_config: IntentPromoterConfig,
    pub(super) scheduler_enabled: bool,
    pub(super) reaper_enabled: bool,
}

impl PreparedSupervisor {
    fn initialization(&self) -> crate::startup::Initialization {
        let enabled = [
            (self.intent_promoter_enabled, INTENT_PROMOTER_TASK),
            (self.worker_enabled, WORKER_TASK),
            (self.scheduler_enabled, SCHEDULER_TASK),
            (self.reaper_enabled, REAPER_TASK),
        ];
        crate::startup::Initialization::new(
            enabled
                .into_iter()
                .filter_map(|(enabled, name)| enabled.then_some(name))
                .collect(),
        )
    }

    /// Start inside an enclosing supervisor that forwards its Tokio stop timestamps.
    /// Both owners must share a runtime or use multithread runtimes with the system
    /// monotonic clock. Validation precedes every native task spawn and mints the
    /// sole [`EnclosingSupervisorShutdown`] capability for forwarding parent clocks.
    ///
    /// Migration: `PreparedSupervisor::start_with_enclosing_clock` now returns
    /// `(Supervisor, EnclosingSupervisorShutdown)` so clock-forwarding authority
    /// requires validated clock-domain compatibility.
    ///
    /// ```no_run
    /// # async fn launch(prepared: runledger_runtime::PreparedSupervisor, budget: runledger_runtime::RuntimeShutdownBudget)
    /// # -> Result<runledger_runtime::RuntimeSettlement, runledger_runtime::RuntimeError> {
    /// let (supervisor, enclosing) = prepared.start_with_enclosing_clock()?;
    /// enclosing.request_shutdown_since(tokio::time::Instant::now());
    /// let report = supervisor.shutdown_report(budget).await;
    /// Ok(report.classify())
    /// # }
    /// ```
    pub fn start_with_enclosing_clock(
        self,
    ) -> Result<(Supervisor, EnclosingSupervisorShutdown), crate::RuntimeError> {
        let parent = tokio::runtime::Handle::try_current()
            .map_err(|source| crate::RuntimeError::MissingTokioRuntime { source })?;
        if !self.clock.shares_domain(&parent) {
            return Err(crate::RuntimeError::IncompatibleShutdownClocks);
        }
        let supervisor = self.start();
        let shutdown = EnclosingSupervisorShutdown {
            handle: supervisor.shutdown.handle(),
        };
        Ok((supervisor, shutdown))
    }

    /// Start the selected native loops on the runtime captured during preparation.
    /// A lifecycle adapter should call this only after accepting ownership.
    /// This starts tasks immediately; the returned supervisor must be driven to
    /// settlement. Runtime death and arbitrary detached handler tasks are outside
    /// native settlement guarantees.
    pub fn start(self) -> Supervisor {
        let initialization = self.initialization();
        let Self {
            pool,
            clock,
            config,
            observers,
            worker_enabled,
            intent_promoter_enabled,
            scheduler_enabled,
            reaper_enabled,
            registry,
            intent_promoter_config,
        } = self;
        let runtime = clock.runtime.clone();
        let (mut shutdown, shutdown_rx) = ShutdownSignal::channel_on(clock);
        shutdown.track_startup(initialization.clone());
        let descendants = crate::settlement::TaskRegistry::supervised(shutdown.clone());
        let mut tasks = TaskGroup::new();
        let observers = JobLifecycleObservers::from_arc_observers(observers)
            .with_settlement(descendants.clone());

        if intent_promoter_enabled {
            let startup = Some(initialization.loop_token(INTENT_PROMOTER_TASK));
            tasks.spawn_on(&runtime, INTENT_PROMOTER_TASK, {
                let pool = pool.clone();
                let registry = registry.clone();
                let shutdown_rx = shutdown_rx.clone();
                async move {
                    crate::intent_promoter::run_intent_promoter_loop_initialized(
                        pool,
                        registry,
                        intent_promoter_config,
                        shutdown_rx,
                        startup,
                    )
                    .await
                }
            });
        }

        if worker_enabled {
            let startup = Some(initialization.loop_token(WORKER_TASK));
            let owned_tasks = descendants.clone();
            tasks.spawn_on(&runtime, WORKER_TASK, {
                let pool = pool.clone();
                let registry = registry.clone();
                let config = config.clone();
                let shutdown_rx = shutdown_rx.clone();
                let observers = observers.clone();
                async move {
                    crate::worker::run_worker_loop_initialized(
                        pool,
                        registry,
                        config,
                        shutdown_rx,
                        observers,
                        startup,
                        owned_tasks,
                    )
                    .await
                }
            });
        }

        if scheduler_enabled {
            let startup = Some(initialization.loop_token(SCHEDULER_TASK));
            tasks.spawn_on(&runtime, SCHEDULER_TASK, {
                let pool = pool.clone();
                let config = config.clone();
                let shutdown_rx = shutdown_rx.clone();
                async move { run_scheduler_loop_initialized(pool, config, shutdown_rx, startup).await }
            });
        }

        if reaper_enabled {
            let startup = Some(initialization.loop_token(REAPER_TASK));
            let owned_tasks = descendants.clone();
            let pool = pool.clone();
            let registry = registry.clone();
            let config = config.clone();
            let shutdown_rx = shutdown_rx.clone();
            let observers = observers.clone();
            tasks.spawn_on(&runtime, REAPER_TASK, async move {
                crate::reaper::run_reaper_loop_initialized(
                    pool,
                    registry,
                    config,
                    shutdown_rx,
                    observers,
                    startup,
                    owned_tasks,
                )
                .await
            });
        }

        Supervisor {
            runtime,
            shutdown,
            tasks,
            initialization,
            descendants,
        }
    }
}
