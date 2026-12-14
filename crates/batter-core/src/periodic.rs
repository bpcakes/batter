//! Serial recurring maintenance components registered via [`register_periodic_in`]. Batter
//! owns scheduling (skipping missed ticks), per-run deadlines, shutdown, and bounded history;
//! recoverable errors never retry early, and remote semantics remain application-owned.
//!
//! ```no_run
//! use batter_core::{
//!     BoxError,
//!     operation::OperationContext,
//!     periodic::{PeriodicPolicy, PeriodicShutdown, PeriodicStartup},
//!     startup::ProtectedStartupScope,
//! };
//! use std::time::Duration;
//!
//! # async fn prune(_scope: OperationContext) -> Result<(), std::io::Error> { Ok(()) }
//! # fn register(scope: &mut ProtectedStartupScope) -> Result<(), BoxError> {
//! let policy = PeriodicPolicy::new(
//!     Duration::from_secs(30),
//!     Duration::from_secs(10),
//!     PeriodicStartup::immediate(),
//!     PeriodicShutdown::StopAtDrain,
//! )?;
//! let reader = batter_core::periodic::register_periodic_in(
//!     scope,
//!     "storage.pruning",
//!     policy,
//!     |scope| async move {
//!         // Replace with the actual bounded maintenance operation. `?` on an
//!         // ordinary application error keeps the schedule running.
//!         prune(scope).await?;
//!         Ok(())
//!     },
//! )?;
//! assert_eq!(reader.snapshot().invocations, 0);
//! # Ok(()) }
//! ```

mod driver;
mod failure;
mod history;
mod policy;
mod schedule;

pub(crate) use failure::PeriodicSuccess;
pub use failure::{PeriodicFailure, PeriodicInitializationExpired, PeriodicOutcome, PeriodicRun};
pub use history::{
    PeriodicCompletion, PeriodicFailureSample, PeriodicReader, PeriodicRecord, PeriodicSummary,
};
pub use policy::{PeriodicPolicy, PeriodicShutdown, PeriodicStartup};

pub(crate) use history::RetainedHistory;

use crate::{
    BoxError, RegistrationError,
    lifecycle::{ComponentExit, ComponentStartup, PeriodicAdmission, SupportObligation},
    operation::OperationContext,
    registration::RegistrationTarget,
};
use history::History;
use std::{future::Future, sync::Arc};

/// Validate and register an inert serial periodic component on `target`.
/// Each run receives a per-run [`OperationContext`]; returning [`PeriodicFailure::Fatal`]
/// triggers process drain, while `?` on an ordinary error records a recoverable failure.
///
/// ```
/// use batter_core::{
///     cleanup::CleanupBudget,
///     lifecycle::{ShutdownBudget, Supervisor},
///     periodic::{
///         PeriodicCompletion, PeriodicFailure, PeriodicPolicy, PeriodicShutdown, PeriodicStartup,
///     },
/// };
/// use std::{convert::Infallible, time::Duration};
///
/// # #[tokio::main(flavor = "current_thread", start_paused = true)]
/// # async fn main() -> Result<(), batter_core::BoxError> {
/// let second = Duration::from_secs(1);
/// let mut supervisor = Supervisor::new(ShutdownBudget::new(
///     second,
///     second,
///     second,
///     CleanupBudget::new(second, second, second)?,
/// )?);
/// let reader = batter_core::periodic::register_periodic_in(
///     &mut supervisor,
///     "storage.pruning",
///     PeriodicPolicy::new(
///         second,
///         second,
///         PeriodicStartup::immediate(),
///         PeriodicShutdown::StopAtDrain,
///     )?,
///     |_scope| async { Ok::<(), PeriodicFailure<Infallible>>(()) },
/// )?;
/// let running = supervisor.start();
/// running.status().wait_ready().await.unwrap();
/// let success = running.shutdown_checked().await?;
/// let summary = &success.report().periodic[0].summary;
/// assert_eq!(summary.completion, PeriodicCompletion::Stopped);
/// assert!(summary.succeeded >= 1);
/// assert_eq!(reader.snapshot().succeeded, summary.succeeded);
/// # Ok(()) }
/// ```
pub fn register_periodic_in<T, F, Fut, E>(
    target: &mut T,
    name: &'static str,
    policy: PeriodicPolicy,
    work: F,
) -> Result<PeriodicReader, RegistrationError>
where
    T: RegistrationTarget + ?Sized,
    F: FnMut(OperationContext) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), PeriodicFailure<E>>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    target
        .registration()
        .register_periodic(Registration::new(name, policy, work))
}

/// Registers serial work that can return [`PeriodicOutcome::Skipped`]. Skips count toward
/// [`PeriodicSummary::invocations`] and [`PeriodicSummary::skipped`] without counting as
/// successes or acknowledging startup.
///
/// ```
/// use batter_core::{
///     cleanup::CleanupBudget,
///     lifecycle::{ShutdownBudget, Supervisor},
///     periodic::{PeriodicFailure, PeriodicOutcome, PeriodicPolicy, PeriodicShutdown,
///         PeriodicStartup, register_skippable_in},
/// };
/// use std::{convert::Infallible, time::Duration};
/// # #[tokio::main(flavor = "current_thread", start_paused = true)]
/// # async fn main() -> Result<(), batter_core::BoxError> {
/// let second = Duration::from_secs(1);
/// let mut supervisor = Supervisor::new(ShutdownBudget::new(
///     second, second, second, CleanupBudget::new(second, second, second)?,
/// )?);
/// let policy = PeriodicPolicy::new(
///     second, second, PeriodicStartup::immediate(), PeriodicShutdown::StopAtDrain,
/// )?;
/// let reader = register_skippable_in(&mut supervisor, "storage.gated", policy, |_| async {
///     Ok::<_, PeriodicFailure<Infallible>>(PeriodicOutcome::Skipped)
/// })?;
/// let running = supervisor.start();
/// running.status().wait_ready().await.unwrap();
/// let success = running.shutdown_checked().await?;
/// let summary = &success.report().periodic[0].summary;
/// assert!(summary.skipped >= 1);
/// assert_eq!(summary.succeeded, 0);
/// assert_eq!(reader.snapshot().skipped, summary.skipped);
/// # Ok(()) }
/// ```
pub fn register_skippable_in<T, F, Fut, E>(
    target: &mut T,
    name: &'static str,
    policy: PeriodicPolicy,
    work: F,
) -> Result<PeriodicReader, RegistrationError>
where
    T: RegistrationTarget + ?Sized,
    F: FnMut(OperationContext) -> Fut + Send + 'static,
    Fut: Future<Output = Result<PeriodicOutcome, PeriodicFailure<E>>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    target
        .registration()
        .register_periodic(Registration::new(name, policy, work))
}

pub(crate) struct Registration<F> {
    pub(crate) name: &'static str,
    policy: PeriodicPolicy,
    work: F,
    history: Arc<History>,
}

impl<F> Registration<F> {
    pub(crate) fn new(name: &'static str, policy: PeriodicPolicy, work: F) -> Self {
        Self {
            name,
            policy,
            work,
            history: History::new(),
        }
    }

    pub(crate) fn reader(&self) -> PeriodicReader {
        self.history.reader(self.name)
    }

    pub(crate) fn retained(&self) -> RetainedHistory {
        RetainedHistory::new(self.name, self.history.clone())
    }

    pub(crate) fn supports_through_drain(&self) -> bool {
        self.policy.shutdown() == PeriodicShutdown::SupportThroughDrain
    }

    pub(crate) fn run<Fut, S, E>(
        self,
        startup: ComponentStartup,
        admission: PeriodicAdmission,
        obligation: SupportObligation,
    ) -> impl Future<Output = Result<ComponentExit, BoxError>> + Send
    where
        F: FnMut(OperationContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<S, PeriodicFailure<E>>> + Send + 'static,
        S: crate::periodic::PeriodicSuccess,
        E: std::error::Error + Send + Sync + 'static,
    {
        driver::drive(self, startup, admission, obligation)
    }
}
