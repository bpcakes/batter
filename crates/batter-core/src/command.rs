//! Finite work with independently owned, bounded LIFO finalization on the Tokio runtime.
//! Install [`crate::redacting_panic_hook`] first in `main` and start via [`Command`];
//! dropping [`CommandOwner`] requests cancellation, but spawned tasks are not owned.

mod driver;
pub(crate) use driver::run_work;
pub(crate) use signals::NoSignals;
mod owner;
mod report;
mod signals;
#[cfg(test)]
mod tests;

pub use driver::{CommandObserver, RunningCommand};
pub use owner::CommandOwner;
pub use report::{
    CommandCause, CommandFailure, CommandOutcome, CommandReport, CommandSuccess,
    SharedCommandReport, check_command,
};

use crate::{
    ConfigurationError, RegistrationError,
    cleanup::{CleanupBudget, CleanupSlot, CleanupStack},
    operation::OperationContext,
};
use std::{future::Future, io, pin::Pin};
use tokio::time::Instant;

/// One allocation permits a command future to borrow its exclusive cleanup scope
/// across native acquisitions and work. Domain result and error types stay concrete.
pub type CommandFuture<'a, T, E> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

/// Inert finite-work specification. No factory runs until started via
/// [`Self::start_with_unix_signals`], [`Self::start_without_signals`], or [`Self::start`].
///
/// ```
/// use batter_core::{BoxError, RegistrationError, cleanup::CleanupBudget, command::Command,
///     operation::OperationOwner};
/// use std::{sync::{Arc, atomic::{AtomicBool, Ordering}}, time::Duration};
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), BoxError> {
/// // No Clone derive: the checked value is moved out, never copied.
/// struct Summary { rows: u32 }
/// let second = Duration::from_secs(1);
/// let cleanup = CleanupBudget::new(second, second, second)?;
/// let released = Arc::new(AtomicBool::new(false));
/// let releasing = released.clone();
/// let command = Command::new(OperationOwner::new(second)?.into_context(), cleanup, move |scope| {
///     Box::pin(async move {
///         // Application reporting hook; this does not acquire a resource.
///         scope.reserve_cleanup("summary.source")?.register(move || async move {
///             releasing.store(true, Ordering::SeqCst);
///             Ok(())
///         });
///         // A ? here returns to the owner, which still runs the finalizer.
///         Ok::<_, RegistrationError>(Summary { rows: 3 })
///     })
/// });
/// // An executable root calls `start_with_unix_signals()?` here instead.
/// let success = command.start_without_signals().finish().await?;
/// assert!(released.load(Ordering::SeqCst));
/// assert_eq!(success.into_value().rows, 3);
/// # Ok(()) }
/// ```
#[must_use = "start this inert command specification, or explicitly drop it"]
pub struct Command<F> {
    context: OperationContext,
    cleanup: CleanupBudget,
    end: Option<Instant>,
    work: F,
}

impl<F> Command<F> {
    /// Bound work by `context`'s deadline and cancellation; cleanup gets its own budget afterward.
    /// Command cancellation never propagates upward into `context`.
    pub fn new<T, E>(context: OperationContext, cleanup: CleanupBudget, work: F) -> Self
    where
        F: for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, T, E>,
    {
        Self {
            context: context.scoped_child(),
            cleanup,
            end: None,
            work,
        }
    }

    /// Reserve cleanup within `total`; work ends at `total.deadline() - cleanup.total_allowance()`.
    /// Validates before running the factory; cleanup cannot extend the total deadline.
    ///
    /// ```
    /// # use batter_core::{command::Command, cleanup::CleanupBudget, operation::OperationContext};
    /// # use std::time::Duration;
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second).unwrap();
    /// let total = batter_core::operation::OperationOwner::new(Duration::from_secs(5)).unwrap().into_context();
    /// let command = Command::within(total, cleanup, |_| Box::pin(async {
    ///     Ok::<_, std::convert::Infallible>(())
    /// })).unwrap();
    /// // The specification is inert until start; dropping it runs no work.
    /// drop(command);
    /// ```
    pub fn within<T, E>(
        total: OperationContext,
        cleanup: CleanupBudget,
        work: F,
    ) -> Result<Self, ConfigurationError>
    where
        F: for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, T, E>,
    {
        let phases = total.reserve_finalization(cleanup.total_allowance())?;
        Ok(Self {
            context: phases.work().clone(),
            cleanup,
            end: Some(total.deadline()),
            work,
        })
    }

    /// Install SIGTERM/SIGINT listeners synchronously and start work with a sole [`CommandOwner`].
    /// Use only at executable roots; signals cancel work and drop listeners before cleanup.
    /// Errors on listener install before spawning (`SIGTERM` stays hooked if `SIGINT` fails).
    /// Panics outside Tokio's signal driver; no time driver gives [`CommandFailure::Coordinator`].
    ///
    /// ```no_run
    /// use batter_core::{BoxError, RegistrationError, cleanup::CleanupBudget,
    ///     command::{Command, CommandFailure}, operation::OperationOwner};
    /// use std::{process::ExitCode, time::Duration};
    /// #[tokio::main(flavor = "current_thread")]
    /// async fn main() -> Result<ExitCode, BoxError> {
    ///     std::panic::set_hook(batter_core::redacting_panic_hook());
    ///     let second = Duration::from_secs(1);
    ///     let cleanup = CleanupBudget::new(second, second, second)?;
    ///     let context = OperationOwner::new(Duration::from_secs(30))?.into_context();
    ///     let owner = Command::new(context, cleanup, |scope| Box::pin(async move {
    ///         scope.stage("export")?;
    ///         Ok::<_, RegistrationError>(String::from("exported"))
    ///     }))
    ///     .start_with_unix_signals()?;
    ///     match owner.finish().await {
    ///         Ok(success) => {
    ///             println!("{}", success.into_value());
    ///             Ok(ExitCode::SUCCESS)
    ///         }
    ///         // Work, interruption and cleanup outcomes remain in the report.
    ///         Err(CommandFailure::Report(report)) => {
    ///             eprintln!("{report:?}");
    ///             Ok(ExitCode::FAILURE)
    ///         }
    ///         Err(CommandFailure::Coordinator(_)) => Ok(ExitCode::FAILURE),
    ///     }
    /// }
    /// ```
    pub fn start_with_unix_signals<T, E>(self) -> io::Result<CommandOwner<T, E>>
    where
        F: for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, T, E> + Send + 'static,
        T: Send + 'static,
        E: Send + 'static,
    {
        signals::start_with(self, signals::UnixStopSignals::install)
    }

    /// Start work and cleanup with a sole [`CommandOwner`], installing no signal listeners.
    /// Needs a Tokio time driver; do not nest another [`Command`] inside running command work.
    pub fn start_without_signals<T, E>(self) -> CommandOwner<T, E>
    where
        F: for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, T, E> + Send + 'static,
        T: Send + 'static,
        E: Send + 'static,
    {
        driver::start_owned(self, signals::NoSignals)
    }

    /// Start work and its cleanup coordinator with a shared `RunningCommand` report.
    /// Requires `Clone + Sync` outputs; use [`Self::start_without_signals`] to move values out.
    ///
    /// ```
    /// use batter_core::{BoxError, command::{Command, check_command}, cleanup::CleanupBudget,
    ///     operation::OperationContext};
    /// use std::{sync::Arc, time::Duration};
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), BoxError> {
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let resource = Arc::new(tokio::sync::Semaphore::new(1));
    /// let acquiring = resource.clone();
    /// let command = Command::new(batter_core::operation::OperationOwner::new(second)?.into_context(), cleanup, move |scope| {
    ///     Box::pin(async move {
    ///         let slot = scope.reserve_cleanup("capacity")?;
    ///         slot.acquire_semaphore(acquiring).await.expect("capacity stays open");
    ///         // A ? here returns to the owner, which still finalizes the permit.
    ///         Ok::<_, batter_core::RegistrationError>(42)
    ///     })
    /// }).start();
    /// let report = check_command(command.wait().await)?;
    /// assert_eq!(report.work.as_ref().ok(), Some(&42));
    /// assert_eq!(resource.available_permits(), 1);
    /// # Ok(()) }
    /// ```
    pub fn start<T, E>(self) -> RunningCommand<T, E>
    where
        F: for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, T, E> + Send + 'static,
        T: Send + Sync + 'static,
        E: Send + Sync + 'static,
    {
        driver::start(self)
    }
}

/// Work context and exclusive cleanup registration for a running command. Reserve slots
/// first, then acquire via [`CleanupSlot::acquire_semaphore`] or [`CleanupSlot::bind_udp`].
pub struct CommandScope {
    context: OperationContext,
    cleanup: CleanupStack,
    stage: &'static str,
}

impl CommandScope {
    /// Request cancellation of this command's work, independently of cleanup.
    pub fn cancel_work(&self) {
        self.context.cancel();
    }

    /// Work deadline and downward cancellation for child operations.
    /// Never capture this context in cleanup hooks; work completion cancels it before cleanup.
    pub fn context(&self) -> &OperationContext {
        &self.context
    }

    /// Attach a validated static stage to the completed report.
    pub fn stage(&mut self, stage: &'static str) -> Result<(), RegistrationError> {
        crate::validation::name(stage)?;
        self.stage = stage;
        Ok(())
    }

    /// Validate and reserve a cleanup slot before native resource acquisition.
    /// Methods like [`CleanupSlot::acquire_semaphore`] install cleanup before returning.
    pub fn reserve_cleanup(
        &mut self,
        name: &'static str,
    ) -> Result<CleanupSlot<'_>, RegistrationError> {
        self.cleanup.reserve(name)
    }
}
