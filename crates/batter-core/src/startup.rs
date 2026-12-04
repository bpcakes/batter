//! Owned initialization, explicit resource registration and running-driver handoff.
//!
//! [`Startup::protected`] is the canonical constructor: its initializer is an
//! ordinary owned async closure over [`ProtectedStartupScope`] that may return
//! typed output, delivered with the running owner by
//! [`StartingSupervisor::finish_with_output`]. Errors stay concrete; an
//! initializer that combines unrelated errors with `?` returns
//! [`ApplicationError`]. Boxed [`StartupFuture`] closures through
//! [`Startup::scoped`] remain the lower-level form.
//!
//! Construction is inert. [`Startup::start`] launches a coordinator that retains
//! the supervisor while the initializer runs and through failed-startup cleanup.
//! Borrowed waiter cancellation leaves that owner alone; dropping the startup
//! handle requests drain. No runtime-death, asynchronous Drop or detached-child
//! cleanup guarantee is implied. Acquisitions remain native futures.
//!
//! Successful initialization hands off to a running service; it does not mean
//! that a finite command has finished. A supervisor with neither critical
//! components nor finite-work capacity reports
//! [`crate::lifecycle::ShutdownCause::EmptySupervisor`], even if cleanup succeeds.
//! For a standalone command, use [`crate::command::Command`] to retain finite
//! work and its registered finalizers independently of borrowed waiters.
//! Configuring finite-work capacity supports component-free process supervision,
//! but does not turn this initializer into a finite-command owner.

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

/// A native initializer future borrowing its startup scope.
/// One box permits that borrow across awaits without a shared resource registry.
///
/// This is the lower-level caller-boxed form accepted by [`Startup::new`] and
/// [`Startup::scoped`]. Protected composition should use
/// [`Startup::protected`], whose async closure is boxed by the library and may
/// return typed output.
pub type StartupFuture<'a, E> = Pin<Box<dyn Future<Output = Result<(), E>> + Send + 'a>>;

/// Inert startup specification. Dropping it abandons the unstarted supervisor
/// without invoking initialization or asynchronous cleanup.
///
/// This executable example initializes a service, handles a real channel request,
/// then shuts down. Its capacity permit stays owned until the service has joined.
/// Application-selected budgets and the supervisor are constructed here, rather
/// than supplied by a hidden caller. See the `finite_command` example for work
/// that finishes without starting a service.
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

    /// Hand off a successfully initialized driver without approving application
    /// readiness. Registered components may still acknowledge their own startup;
    /// admission remains [`crate::lifecycle::Readiness::Starting`] until the
    /// caller consumes the returned
    /// [`crate::lifecycle::UnapprovedSupervisor`] approval capability.
    ///
    /// This is useful for a staged composition root that can run infrastructure
    /// before its business handler is available. Initialization failure retains
    /// the same owned cleanup behavior as [`Self::new`].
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

    /// Launch owned startup on the current Tokio runtime.
    /// Captured values must be owned and Send; failures remain concrete E.
    /// The runtime must outlive initialization, handoff and awaited cleanup.
    pub fn start<E>(self) -> StartingSupervisor<E>
    where
        F: for<'a> FnOnce(&'a mut StartupScope) -> StartupFuture<'a, E> + Send + 'static,
        E: Send + Sync + 'static,
    {
        driver::start(self)
    }
}

/// An inert startup specification whose successful handoff retains the one-shot
/// application-readiness decision. Obtain this through
/// [`Startup::without_readiness_approval`]; that method's example demonstrates
/// the complete pending-to-running transition.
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
    /// Construct the canonical protected startup specification from an owned
    /// async closure.
    ///
    /// The initializer receives a [`ProtectedStartupScope`], with no supervisor
    /// or operation-context accessor. It can set stage metadata, reserve
    /// finalization before acquisition and lend sealed registration authority
    /// to supported adapters, borrowing the scope across awaits. The library
    /// boxes its future. Its `Ok` value is delivered with the running owner by
    /// [`StartingSupervisor::finish_with_output`], never to observers; a failed
    /// startup never yields it. `E` stays concrete: use a concrete error type,
    /// or [`ApplicationError`] when `?` combines unrelated errors. Construction
    /// is inert; [`ScopedStartup::start`] uses the owned coordinator shared with
    /// [`Startup::scoped`], including its cleanup, signal and approval policies.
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

    /// Construct a protected startup specification from a caller-boxed
    /// [`StartupFuture`] closure.
    ///
    /// This lower-level form predates [`Self::protected`] and remains for
    /// existing callers. It has the same protected scope, coordinator and
    /// policies, but no typed output and requires `Box::pin` at the call site.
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
    pub(crate) fn owned_shutdown_handle(&self) -> crate::lifecycle::ShutdownHandle {
        self.supervisor.owned_shutdown_handle()
    }

    /// Keep readiness application-controlled after successful initialization.
    #[must_use = "the returned startup specification contains the selected approval policy"]
    pub fn without_readiness_approval(self) -> DeferredScopedStartup<F> {
        DeferredScopedStartup { startup: self }
    }

    /// Select library-owned Unix SIGTERM/SIGINT handling for this startup.
    ///
    /// Selection is inert. [`Self::start`] validates and reserves `name`, then
    /// installs both native listeners synchronously before returning its owner.
    /// Selecting more than once is retained as
    /// [`InitializationError::SignalPolicyAlreadySelected`] during started
    /// cleanup; it is never last-wins. Dropping the unstarted specification
    /// installs nothing. Tokio's process-wide signal disposition is not restored
    /// when listeners are dropped. Select signals only at an executable root,
    /// whose `main` installs [`crate::redacting_panic_hook`] as its first
    /// statement; startup installs no panic hook.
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

    /// Launch protected owned startup on the current Tokio runtime.
    ///
    /// Application failures are retained as
    /// [`InitializationError::Application`] without strengthening `E`'s bounds.
    /// Typed output is delivered by [`StartingSupervisor::finish_with_output`];
    /// a boxed [`StartupFuture`] initializer has unit output and can use
    /// [`StartingSupervisor::finish`].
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

/// A protected startup specification whose successful handoff retains the
/// one-shot application-readiness decision. Obtain this through
/// [`ScopedStartup::without_readiness_approval`] and consume the handed-off
/// [`crate::lifecycle::UnapprovedSupervisor`] after the extra readiness checks.
#[must_use = "start the specification or explicitly abandon deferred startup"]
pub struct DeferredScopedStartup<F> {
    startup: ScopedStartup<F>,
}

impl<F> DeferredScopedStartup<F> {
    /// Select library-owned Unix signals while retaining deferred approval.
    ///
    /// As with [`ScopedStartup::with_unix_signals`], select signals only at an
    /// executable root, whose `main` installs [`crate::redacting_panic_hook`]
    /// as its first statement.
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

/// Registration-constrained access while an owned initializer runs.
///
/// This scope deliberately exposes no supervisor, context, process-start, or
/// cleanup-extraction operation. Application-owned handles captured before
/// startup remain application-owned and are not restricted by this view.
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

    /// Configure the unstarted supervisor using its existing native APIs.
    ///
    /// Reserve cleanup names and use supported native acquisition methods or
    /// adapter-owned acquisition. Manual registration is a lower-level handoff.
    /// Resources or cleanup explicitly extracted/replaced here leave
    /// this owner's contract. Do not start a replacement driver from this borrow.
    pub fn supervisor(&mut self) -> &mut Supervisor {
        &mut self.supervisor
    }
}
