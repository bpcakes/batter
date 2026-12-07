//! Owned initialization, resource registration, and running-driver handoff. Use
//! [`Startup::protected`] with [`ProtectedStartupScope`]; inert until [`Startup::start`].
//! Use [`crate::command::Command`] for standalone finite commands.

mod application;
mod driver;
mod handoff;
mod initializer;
mod report;
mod signals;

pub use crate::{PanicPayload, PanicPayloadBusy};
pub use application::ApplicationError;
pub use handoff::{StartingSupervisor, StartupObserver, StartupOutcome};
pub use initializer::Initializer;
pub use report::{InitializationError, StartupCause, StartupError, StartupFailure};

use crate::{
    RegistrationError,
    cleanup::{CleanupBudget, CleanupSlot},
    lifecycle::Supervisor,
    operation::OperationContext,
    registration::{Registration, RegistrationTarget},
};
use std::{future::Future, pin::Pin};

/// Caller-boxed initializer future borrowing its startup scope for [`Startup::new`] and
/// [`Startup::scoped`]; prefer [`Startup::protected`].
pub type StartupFuture<'a, E> = Pin<Box<dyn Future<Output = Result<(), E>> + Send + 'a>>;

/// Inert startup specification; dropping it abandons the unstarted supervisor without
/// invoking initialization or asynchronous cleanup.
///
/// ```
/// use batter_core::{
///     BoxError, cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor},
///     operation::OperationContext, startup::Startup,
/// };
/// use std::{sync::Arc, time::Duration};
/// use tokio::sync::{mpsc, oneshot, Semaphore};
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), BoxError> {
/// let second = Duration::from_secs(1);
/// let cleanup = CleanupBudget::new(second, second, second)?;
/// let supervisor = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
/// let context = batter_core::operation::OperationOwner::new(second)?.into_context();
/// let request_context = batter_core::operation::OperationOwner::new(second)?.into_context();
/// let capacity = Arc::new(Semaphore::new(1));
/// let acquiring = capacity.clone();
/// let (requests, mut inbox) = mpsc::channel::<(u32, oneshot::Sender<u32>)>(1);
/// let starting = Startup::scoped(supervisor, context, cleanup, move |scope| Box::pin(async move {
///     scope.stage("service.capacity")?;
///     let slot = scope.reserve_cleanup("service.capacity")?;
///     slot.acquire_semaphore(acquiring).await.expect("capacity remains open");
///     scope.registration().register("doubler", move |startup| async move {
///         // The initialized inbox is now owned by this task.
///         let shutdown = startup.acknowledge_started();
///         loop {
///             tokio::select! {
///                 biased;
///                 _ = shutdown.draining() => break,
///                 request = inbox.recv() => {
///                     let Some((value, reply)) = request else { break };
///                     let _ = reply.send(value.saturating_mul(2));
///                 }
///             }
///         }
///         Ok(shutdown.stopped())
///     })?;
///     Ok::<_, batter_core::RegistrationError>(())
/// })).with_unix_signals("signals").start();
/// let running = starting.finish().await?;
/// // Keep requests alive until shutdown: an early critical task exit is a failure.
/// let response = request_context.run("service.request", |_| async {
///     running.status().wait_ready().await
///         .map_err(|_| std::io::Error::other("service did not become ready"))?;
///     let (reply, response) = oneshot::channel();
///     requests.send((21, reply)).await?;
///     Ok::<_, BoxError>(response.await?)
/// }).await;
/// let shutdown = running.shutdown_checked().await;
/// // Both outcomes remain available after teardown, including if the request failed.
/// assert_eq!(response.ok(), Some(42));
/// shutdown?;
/// assert_eq!(capacity.available_permits(), 1);
/// # Ok(()) }
/// ```
pub struct Startup<F> {
    supervisor: Supervisor,
    context: OperationContext,
    cleanup: CleanupBudget,
    initialize: F,
}

impl<F> Startup<F> {
    /// Construct without invoking the initializer or spawning work.
    /// The context bounds initialization; cleanup uses its separate explicit budget.
    pub fn new<E>(
        supervisor: Supervisor,
        context: OperationContext,
        cleanup: CleanupBudget,
        initialize: F,
    ) -> Self
    where
        F: for<'a> FnOnce(&'a mut StartupScope) -> StartupFuture<'a, E>,
    {
        Self {
            supervisor,
            context,
            cleanup,
            initialize,
        }
    }

    /// Defer readiness approval after initialization until
    /// [`crate::lifecycle::UnapprovedSupervisor`] is consumed (admission remains
    /// [`crate::lifecycle::Readiness::Starting`]).
    ///
    /// ```
    /// use batter_core::{
    ///     cleanup::CleanupBudget,
    ///     lifecycle::{Readiness, ShutdownBudget, Supervisor},
    ///     operation::OperationContext,
    ///     startup::Startup,
    /// };
    /// use std::time::Duration;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), batter_core::BoxError> {
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let mut supervisor = Supervisor::new(ShutdownBudget::new(
    ///     second, second, second, cleanup,
    /// )?);
    /// supervisor.register("worker", |startup| async move {
    ///     let shutdown = startup.acknowledge_started();
    ///     shutdown.draining().await;
    ///     Ok(shutdown.stopped())
    /// })?;
    /// let starting = Startup::new(
    ///     supervisor,
    ///     batter_core::operation::OperationOwner::new(second)?.into_context(),
    ///     cleanup,
    ///     |_| Box::pin(async { Ok::<_, std::io::Error>(()) }),
    /// )
    /// .without_readiness_approval()
    /// .start();
    /// let pending = starting.finish().await?;
    /// assert_eq!(pending.status().readiness(), Readiness::Starting);
    /// let running = pending.approve_readiness();
    /// running.status().wait_ready().await.unwrap();
    /// assert!(running.shutdown_checked().await?.report().is_success());
    /// # Ok(()) }
    /// ```
    #[must_use = "the returned startup specification contains the selected approval policy"]
    pub fn without_readiness_approval(self) -> DeferredStartup<F> {
        DeferredStartup { startup: self }
    }

    /// Launch owned startup on the current Tokio runtime (`Send` captures, concrete `E`).
    /// The runtime must outlive initialization, handoff, and awaited cleanup.
    pub fn start<E>(self) -> StartingSupervisor<E>
    where
        F: for<'a> FnOnce(&'a mut StartupScope) -> StartupFuture<'a, E> + Send + 'static,
        E: Send + Sync + 'static,
    {
        driver::start(self)
    }
}

/// Inert startup specification retaining the one-shot readiness approval decision.
/// Obtain via [`Startup::without_readiness_approval`].
#[must_use = "start the specification or explicitly abandon deferred startup"]
pub struct DeferredStartup<F> {
    startup: Startup<F>,
}

impl<F> DeferredStartup<F> {
    /// Launch owned startup and return an unapproved running owner on success.
    pub fn start<E>(self) -> StartingSupervisor<E, crate::lifecycle::UnapprovedSupervisor>
    where
        F: for<'a> FnOnce(&'a mut StartupScope) -> StartupFuture<'a, E> + Send + 'static,
        E: Send + Sync + 'static,
    {
        driver::start_deferred(self)
    }
}

impl Startup<()> {
    /// Construct a protected startup specification from an owned async closure over
    /// [`ProtectedStartupScope`]. `Ok` output is delivered via
    /// [`StartingSupervisor::finish_with_output`]; use [`ApplicationError`] for erased errors.
    ///
    /// ```
    /// use batter_core::{
    ///     BoxError, cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor},
    ///     operation::OperationOwner, startup::{ApplicationError, Startup},
    /// };
    /// use std::time::Duration;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), BoxError> {
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let process = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
    /// let context = OperationOwner::new(second)?.into_context();
    /// let starting = Startup::protected(process, context, cleanup, async |scope| {
    ///     scope.stage("listener.bind")?;
    ///     let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    ///     let address = listener.local_addr()?;
    ///     scope.registration().register("accept", move |startup| async move {
    ///         let shutdown = startup.acknowledge_started();
    ///         loop {
    ///             tokio::select! {
    ///                 biased;
    ///                 _ = shutdown.draining() => break,
    ///                 accepted = listener.accept() => drop(accepted),
    ///             }
    ///         }
    ///         Ok(shutdown.stopped())
    ///     })?;
    ///     Ok::<_, ApplicationError>(address)
    /// })
    /// .start();
    /// // Startup failure propagates with `?`; the address arrives with the owner.
    /// let (running, address) = starting.finish_with_output().await?;
    /// assert!(address.ip().is_loopback());
    /// running.status().wait_ready().await.unwrap();
    /// running.shutdown_checked().await?;
    /// # Ok(()) }
    /// ```
    pub fn protected<F, T, E>(
        supervisor: Supervisor,
        context: OperationContext,
        cleanup: CleanupBudget,
        initialize: F,
    ) -> ScopedStartup<F>
    where
        F: AsyncFnOnce(&mut ProtectedStartupScope) -> Result<T, E> + Initializer<E, Output = T>,
    {
        ScopedStartup {
            supervisor,
            context,
            cleanup,
            signals: signals::SignalPolicy::default(),
            initialize,
        }
    }

    /// Construct a unit-output protected startup specification from a caller-boxed
    /// [`StartupFuture`] closure (prefer [`Self::protected`]).
    ///
    /// ```
    /// use batter_core::{cleanup::CleanupBudget,
    ///     lifecycle::{ShutdownBudget, Supervisor}, operation::OperationContext,
    ///     startup::Startup};
    /// use std::time::Duration;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), batter_core::BoxError> {
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let process = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
    /// let starting = Startup::scoped(process, batter_core::operation::OperationOwner::new(second)?.into_context(), cleanup,
    ///     |scope| Box::pin(async move {
    ///         scope.reserve_cleanup("dependency")?.register(|| async { Ok(()) });
    ///         scope.registration().register("worker", |startup| async move {
    ///             let shutdown = startup.acknowledge_started();
    ///             shutdown.draining().await;
    ///             Ok(shutdown.stopped())
    ///         })?;
    ///         Ok::<_, batter_core::RegistrationError>(())
    ///     })).start();
    /// let running = starting.finish().await?;
    /// running.status().wait_ready().await.unwrap();
    /// running.shutdown_checked().await?;
    /// # Ok(()) }
    /// ```
    pub fn scoped<F, E>(
        supervisor: Supervisor,
        context: OperationContext,
        cleanup: CleanupBudget,
        initialize: F,
    ) -> ScopedStartup<F>
    where
        F: for<'a> FnOnce(&'a mut ProtectedStartupScope) -> StartupFuture<'a, E>,
    {
        ScopedStartup {
            supervisor,
            context,
            cleanup,
            signals: signals::SignalPolicy::default(),
            initialize,
        }
    }
}

/// Inert protected startup specification returned by [`Startup::protected`]
/// and [`Startup::scoped`].
pub struct ScopedStartup<F> {
    supervisor: Supervisor,
    context: OperationContext,
    cleanup: CleanupBudget,
    signals: signals::SignalPolicy,
    initialize: F,
}

impl<F> ScopedStartup<F> {
    pub(crate) fn shutdown_handle(&self) -> crate::lifecycle::ShutdownHandle {
        self.supervisor.handle()
    }

    /// Keep readiness application-controlled after successful initialization.
    #[must_use = "the returned startup specification contains the selected approval policy"]
    pub fn without_readiness_approval(self) -> DeferredScopedStartup<F> {
        DeferredScopedStartup { startup: self }
    }

    /// Select library-owned Unix SIGTERM/SIGINT handling for this startup.
    /// Listeners install process-wide in [`Self::start`]; selecting twice yields
    /// [`InitializationError::SignalPolicyAlreadySelected`]. Use only at roots with
    /// [`crate::redacting_panic_hook`].
    ///
    /// ```no_run
    /// # use batter_core::{cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor}, operation::OperationContext, startup::Startup};
    /// # use std::time::Duration;
    /// # fn configured() -> Result<(), batter_core::BoxError> {
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let process = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
    /// let startup = Startup::scoped(process, batter_core::operation::OperationOwner::new(second)?.into_context(), cleanup,
    ///     |_scope| Box::pin(async { Ok::<_, batter_core::RegistrationError>(()) }))
    ///     .with_unix_signals("signals");
    /// // `startup.start()` installs both listeners before returning its owner.
    /// # drop(startup); Ok(()) }
    /// ```
    #[must_use = "the returned startup specification contains the selected Unix signal policy"]
    pub fn with_unix_signals(mut self, name: &'static str) -> Self {
        self.signals = self.signals.select(name);
        self
    }

    /// Launch protected owned startup on the current Tokio runtime, retaining application
    /// failures as [`InitializationError::Application`]. Retrieve output via
    /// [`StartingSupervisor::finish_with_output`] (or [`StartingSupervisor::finish`] for `()`).
    pub fn start<E>(
        self,
    ) -> StartingSupervisor<InitializationError<E>, crate::lifecycle::RunningSupervisor, F::Output>
    where
        F: Initializer<E>,
        E: Send + Sync + 'static,
    {
        driver::start_scoped(self)
    }
}

/// Protected startup specification that retains the one-shot readiness decision.
/// Created by [`ScopedStartup::without_readiness_approval`]; approve the returned
/// [`crate::lifecycle::UnapprovedSupervisor`] after extra checks.
#[must_use = "start the specification or explicitly abandon deferred startup"]
pub struct DeferredScopedStartup<F> {
    startup: ScopedStartup<F>,
}

impl<F> DeferredScopedStartup<F> {
    /// Select library-owned Unix signals while retaining deferred readiness approval.
    /// Use only at an executable root running [`crate::redacting_panic_hook`] first.
    #[must_use = "the returned startup specification contains the selected Unix signal policy"]
    pub fn with_unix_signals(mut self, name: &'static str) -> Self {
        self.startup = self.startup.with_unix_signals(name);
        self
    }

    /// Launch protected startup and return an unapproved running owner on
    /// success, with any typed output from [`StartingSupervisor::finish_with_output`].
    pub fn start<E>(
        self,
    ) -> StartingSupervisor<InitializationError<E>, crate::lifecycle::UnapprovedSupervisor, F::Output>
    where
        F: Initializer<E>,
        E: Send + Sync + 'static,
    {
        driver::start_scoped_deferred(self)
    }
}

/// Registration-constrained supervisor view passed to an owned initializer.
/// Exposes no supervisor, context, process-start, or cleanup-extraction operations.
///
/// ```compile_fail,E0599
/// # fn restricted(scope: &mut batter_core::startup::ProtectedStartupScope) {
/// let _ = scope.supervisor();
/// # }
/// ```
///
/// ```compile_fail,E0599
/// # fn restricted(scope: &mut batter_core::startup::ProtectedStartupScope) {
/// let _replacement = scope.start();
/// # }
/// ```
pub struct ProtectedStartupScope {
    supervisor: Supervisor,
    stage: &'static str,
}

impl ProtectedStartupScope {
    /// Set redacted application stage metadata after validating its name.
    pub fn stage(&mut self, stage: &'static str) -> Result<(), RegistrationError> {
        crate::validation::name(stage)?;
        self.stage = stage;
        Ok(())
    }

    /// Reserve finalizer ownership for supported native acquisition or a lower-level handoff.
    pub fn reserve_cleanup(
        &mut self,
        name: &'static str,
    ) -> Result<CleanupSlot<'_>, RegistrationError> {
        self.supervisor.reserve_cleanup(name)
    }

    /// Borrow registration-only authority for ordinary or native components.
    pub fn registration(&mut self) -> Registration<'_> {
        Registration::new(&mut self.supervisor)
    }
}

impl crate::registration::private::Sealed for ProtectedStartupScope {}
impl RegistrationTarget for ProtectedStartupScope {
    fn registration(&mut self) -> Registration<'_> {
        ProtectedStartupScope::registration(self)
    }
}

/// Exclusive access to the supervisor while its owned initializer runs.
pub struct StartupScope {
    supervisor: Supervisor,
    stage: &'static str,
}

impl StartupScope {
    /// Set application-owned stage metadata using the component-name contract.
    /// Error diagnostics expose this validated static name, never cause contents.
    pub fn stage(&mut self, stage: &'static str) -> Result<(), RegistrationError> {
        crate::validation::name(stage)?;
        self.stage = stage;
        Ok(())
    }

    /// Borrow the unstarted supervisor for configuration and resource registration.
    /// Resources or cleanup extracted or replaced here leave this owner's contract; do not
    /// start a replacement driver from this borrow.
    pub fn supervisor(&mut self) -> &mut Supervisor {
        &mut self.supervisor
    }
}
