//! Protected service lifecycle from [`crate::startup::ScopedStartup`] through diagnostic
//! finalization via [`start`] or [`start_with_readiness`]. Dropping the owner requests drain;
//! binaries must install [`crate::redacting_panic_hook`] at the start of `main`.
//!
//! ```no_run
//! use batter_core::{cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor},
//!     operation::OperationOwner, service::{self, NoDiagnostics}, startup::Startup};
//! use std::time::Duration;
//! # async fn example() -> Result<(), batter_core::BoxError> {
//! let second = Duration::from_secs(1);
//! let cleanup = CleanupBudget::new(second, second, second)?;
//! let supervisor = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
//! let startup = Startup::scoped(supervisor, OperationOwner::new(second)?.into_context(),
//!     cleanup, |_| Box::pin(async { Ok::<_, std::io::Error>(()) }));
//! let owner = service::start(startup, NoDiagnostics);
//! let observer = owner.observer();
//! drop(owner); // Request drain; the independent coordinator retains cleanup.
//! let completion = observer.wait().await;
//! let _service = completion.service();
//! let _diagnostics = completion.diagnostics();
//! # Ok(()) }
//! ```

mod coverage;
mod driver;
mod readiness;
mod report;

pub use coverage::{CompletionCoverage, IncompleteCoverage, RetainedCompletion};
pub use driver::{ServiceObserver, ServiceOwner, start};
pub use readiness::{
    ServiceReadinessError, ServiceStartError, StartingService, start_with_readiness,
};
pub use report::{DiagnosticOutcome, ServiceCompletion, ServiceOutcome};

use crate::completion::wait_published;
use tokio::sync::watch;

/// Extension seam for diagnostic adapters (prefer supported adapters).
/// Installation must be synchronous and inert; the task awaits `completion` before
/// finalizing `Report`, bounds its own I/O, and never drives or cancels the service.
pub trait Diagnostics: Send + 'static {
    /// Adapter-owned report, retained separately from the service result.
    type Report: Send + Sync + 'static;

    /// Install once, returning the independently driven diagnostic future.
    fn install(
        self,
        completion: DiagnosticCompletion,
    ) -> impl Future<Output = Self::Report> + Send + 'static;
}

/// Opaque observation supplied only by [`start`] to a diagnostic adapter.
/// This carries no shutdown authority and cannot be constructed by consumers.
///
/// ```compile_fail
/// use batter_core::service::{CompletionCoverage, DiagnosticCompletion};
/// let (_, receiver) = tokio::sync::watch::channel::<Option<CompletionCoverage>>(None);
/// let _completion = DiagnosticCompletion(receiver);
/// ```
pub struct DiagnosticCompletion(watch::Receiver<Option<CompletionCoverage>>);

impl DiagnosticCompletion {
    /// Wait for service completion retention before diagnostic finalization.
    /// Cancelling does not stop the service; panics if runtime shutdown prevents publication.
    pub async fn wait(self) -> RetainedCompletion {
        RetainedCompletion(
            wait_published(self.0)
                .await
                .expect("service monitor retains publication"),
        )
    }
}

/// Explicit selection of no diagnostic installation or work.
pub struct NoDiagnostics;

impl Diagnostics for NoDiagnostics {
    type Report = ();

    async fn install(self, completion: DiagnosticCompletion) {
        let _ = completion.wait().await;
    }
}
