//! Exhaustive shutdown classification separating clean stops after earlier
//! callback interruptions from shutdown failures.

use super::{
    DriverOutcome, RunningSupervisor, SharedShutdownReport, ShutdownFailure, ShutdownSuccess,
    SupervisorObserver, UnapprovedSupervisor, report::ReportClassification,
};
use std::num::NonZeroU64;

/// Evidence that shutdown settled cooperatively after earlier callback
/// interruptions and all registered finalizers succeeded under an explicit
/// callback-ownership obligation.
///
/// Only library classification of a completed report can construct this value.
/// Formatting omits retained task, cleanup and panic error contents.
///
/// ```compile_fail,E0451
/// use batter_core::lifecycle::CleanedUpAfterEarlierInterruptions;
/// use std::num::NonZeroU64;
/// fn forge() -> CleanedUpAfterEarlierInterruptions {
///     CleanedUpAfterEarlierInterruptions {
///         report: panic!("cannot forge"),
///         interruptions: NonZeroU64::MIN,
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct CleanedUpAfterEarlierInterruptions {
    report: SharedShutdownReport,
    interruptions: NonZeroU64,
}

impl CleanedUpAfterEarlierInterruptions {
    /// Total callback interruptions observed before shutdown began across
    /// managed components.
    #[must_use]
    pub fn count(&self) -> NonZeroU64 {
        self.interruptions
    }

    /// Borrow the completed report for application diagnostics.
    #[must_use]
    pub fn report(&self) -> &SharedShutdownReport {
        &self.report
    }

    /// Consume this witness into the shared report.
    pub fn into_report(self) -> SharedShutdownReport {
        self.report
    }
}

/// Evidence that shutdown settled cooperatively, while registered finalizers
/// were conservatively skipped solely because callbacks were interrupted before
/// shutdown began.
///
/// Only library classification of a completed report can construct this value.
/// Formatting omits retained task, cleanup and panic error contents.
///
/// ```compile_fail,E0451
/// use batter_core::lifecycle::CleanupSkippedAfterEarlierInterruptions;
/// use std::num::NonZeroU64;
/// fn forge() -> CleanupSkippedAfterEarlierInterruptions {
///     CleanupSkippedAfterEarlierInterruptions {
///         report: panic!("cannot forge"),
///         interruptions: NonZeroU64::MIN,
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct CleanupSkippedAfterEarlierInterruptions {
    report: SharedShutdownReport,
    interruptions: NonZeroU64,
}

impl CleanupSkippedAfterEarlierInterruptions {
    /// Total callback interruptions observed before shutdown began across
    /// managed components.
    #[must_use]
    pub fn count(&self) -> NonZeroU64 {
        self.interruptions
    }

    /// Borrow the completed report for application diagnostics.
    #[must_use]
    pub fn report(&self) -> &SharedShutdownReport {
        &self.report
    }

    /// Consume this witness into the shared report.
    pub fn into_report(self) -> SharedShutdownReport {
        self.report
    }
}

/// Exhaustive process shutdown classification, separating a clean stop after
/// earlier callback interruptions from shutdown failures.
///
/// Match all four variants at the application exit boundary instead of
/// inspecting [`super::ShutdownReport`] fields by hand.
///
/// ```no_run
/// use batter_core::lifecycle::{RunningSupervisor, ShutdownOutcome};
/// use std::process::ExitCode;
///
/// async fn finish(running: &RunningSupervisor) -> ExitCode {
///     match running.wait_outcome().await {
///         ShutdownOutcome::Clean(_)
///         | ShutdownOutcome::CleanedUpAfterEarlierInterruptions(_) => ExitCode::SUCCESS,
///         ShutdownOutcome::CleanupSkippedAfterEarlierInterruptions(_)
///         | ShutdownOutcome::Failed(_) => ExitCode::FAILURE,
///     }
/// }
/// ```
#[derive(Debug, Clone)]
#[must_use = "match the shutdown outcome to handle failures and skipped cleanup"]
pub enum ShutdownOutcome {
    /// Shutdown succeeded with no earlier callback interruptions and all finalizers completed.
    Clean(ShutdownSuccess),
    /// Shutdown settled cooperatively after earlier callback interruptions, and all
    /// registered finalizers succeeded under an explicit callback-ownership obligation.
    CleanedUpAfterEarlierInterruptions(CleanedUpAfterEarlierInterruptions),
    /// Shutdown settled cooperatively, while registered finalizers were conservatively
    /// skipped solely because callbacks were interrupted before shutdown began.
    CleanupSkippedAfterEarlierInterruptions(CleanupSkippedAfterEarlierInterruptions),
    /// A task, managed component, finalizer, or coordinator failed.
    Failed(ShutdownFailure),
}

impl ShutdownOutcome {
    /// Classify a checked shutdown result into its exhaustive outcome without
    /// reading [`super::ShutdownReport`] fields.
    pub fn from_checked(outcome: Result<ShutdownSuccess, ShutdownFailure>) -> Self {
        match outcome {
            Ok(success) => Self::Clean(success),
            Err(ShutdownFailure::Report(report)) => report.classify(),
            Err(ShutdownFailure::Coordinator(error)) => {
                Self::Failed(ShutdownFailure::Coordinator(error))
            }
        }
    }

    /// Borrow the completed report when the coordinator produced one.
    #[must_use]
    pub fn report(&self) -> Option<&SharedShutdownReport> {
        match self {
            Self::Clean(success) => Some(success.report()),
            Self::CleanedUpAfterEarlierInterruptions(settled) => Some(settled.report()),
            Self::CleanupSkippedAfterEarlierInterruptions(skipped) => Some(skipped.report()),
            Self::Failed(ShutdownFailure::Report(report)) => Some(report),
            Self::Failed(ShutdownFailure::Coordinator(_)) => None,
        }
    }
}

impl From<Result<ShutdownSuccess, ShutdownFailure>> for ShutdownOutcome {
    fn from(outcome: Result<ShutdownSuccess, ShutdownFailure>) -> Self {
        Self::from_checked(outcome)
    }
}

/// Classify a raw [`DriverOutcome`] into an exhaustive [`ShutdownOutcome`].
pub fn classify_shutdown(outcome: DriverOutcome) -> ShutdownOutcome {
    match outcome {
        Ok(report) => report.classify(),
        Err(error) => ShutdownOutcome::Failed(ShutdownFailure::Coordinator(error)),
    }
}

impl SharedShutdownReport {
    /// Classify this completed report into an exhaustive [`ShutdownOutcome`]
    /// without inspecting individual report fields.
    pub fn classify(&self) -> ShutdownOutcome {
        let report = self.clone();
        match self.classification() {
            ReportClassification::Clean => ShutdownOutcome::Clean(ShutdownSuccess { report }),
            ReportClassification::CleanedUpAfterEarlierInterruptions(interruptions) => {
                ShutdownOutcome::CleanedUpAfterEarlierInterruptions(
                    CleanedUpAfterEarlierInterruptions {
                        report,
                        interruptions,
                    },
                )
            }
            ReportClassification::CleanupSkippedAfterEarlierInterruptions(interruptions) => {
                ShutdownOutcome::CleanupSkippedAfterEarlierInterruptions(
                    CleanupSkippedAfterEarlierInterruptions {
                        report,
                        interruptions,
                    },
                )
            }
            ReportClassification::Failed => {
                ShutdownOutcome::Failed(ShutdownFailure::Report(report))
            }
        }
    }
}

impl SupervisorObserver {
    /// Wait for exhaustive shutdown classification without owning or stopping
    /// the process.
    ///
    /// # Panics
    ///
    /// Panics if the completion monitor is dropped before publication; see
    /// [`Self::wait_report`].
    pub async fn wait_outcome(&self) -> ShutdownOutcome {
        classify_shutdown(self.wait_report().await)
    }
}

impl UnapprovedSupervisor {
    /// Await exhaustive shutdown classification without approving readiness or
    /// requesting shutdown.
    ///
    /// # Panics
    ///
    /// Panics if the monitor is dropped before publication; see
    /// [`SupervisorObserver::wait_report`].
    pub async fn wait_outcome(&self) -> ShutdownOutcome {
        self.running.wait_outcome().await
    }

    /// Request shutdown and await exhaustive classification without approving
    /// readiness.
    ///
    /// # Panics
    ///
    /// Panics if the monitor is dropped before publication; see
    /// [`SupervisorObserver::wait_report`].
    pub async fn shutdown_outcome(&self) -> ShutdownOutcome {
        self.running.shutdown_outcome().await
    }
}

impl RunningSupervisor {
    /// Await exhaustive shutdown classification without requesting shutdown or
    /// transferring ownership.
    ///
    /// # Panics
    ///
    /// Panics if the monitor is dropped before publication; see
    /// [`SupervisorObserver::wait_report`].
    pub async fn wait_outcome(&self) -> ShutdownOutcome {
        self.observer.wait_outcome().await
    }

    /// Request shutdown and await exhaustive classification. Cancelling this
    /// waiter does not stop the separately owned shutdown/cleanup coordinator.
    ///
    /// # Panics
    ///
    /// Panics if the monitor is dropped before publication; see
    /// [`SupervisorObserver::wait_report`].
    pub async fn shutdown_outcome(&self) -> ShutdownOutcome {
        self.owner.handle.request();
        self.wait_outcome().await
    }
}
