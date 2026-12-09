use crate::{
    DiagnosticCause, RedactedDiagnostic,
    cleanup::{CleanupOutcome, CleanupReport},
    command::{CommandCause, CommandFailure, CommandReport, SharedCommandReport},
};

use super::coordinator_cause;

impl RedactedDiagnostic for CleanupReport {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        if self.is_success() {
            return DiagnosticCause::new("cleanup.succeeded", "cleanup completed without failures");
        }
        if let Some(record) = self
            .records
            .iter()
            .find(|r| r.outcome != CleanupOutcome::Succeeded)
        {
            return match record.outcome {
                CleanupOutcome::Panicked => {
                    DiagnosticCause::new("cleanup.panicked", "cleanup finalizer panicked")
                }
                CleanupOutcome::Unjoined => {
                    DiagnosticCause::new("cleanup.unjoined", "cleanup finalizer remained unjoined")
                }
                CleanupOutcome::TimedOut => {
                    DiagnosticCause::new("cleanup.timed_out", "cleanup finalizer timed out")
                }
                CleanupOutcome::Cancelled => {
                    DiagnosticCause::new("cleanup.cancelled", "cleanup finalizer was cancelled")
                }
                CleanupOutcome::Failed => {
                    DiagnosticCause::new("cleanup.failed", "cleanup finalizer failed")
                }
                CleanupOutcome::Succeeded => unreachable!(),
            };
        }
        DiagnosticCause::new("cleanup.skipped", "cleanup finalizers were skipped")
    }
}

impl<E> CommandCause<E> {
    /// Extract a redacted diagnostic cause by projecting a returned error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Failed(error) => map(error),
            Self::Interrupted(reason) => reason.diagnostic_cause(),
            Self::Panicked(_) => DiagnosticCause::new("command.panicked", "command work panicked"),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for CommandCause<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E> CommandReport<T, E> {
    /// Extract a redacted diagnostic cause by projecting a foreign work error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        if let Err(cause) = &self.work {
            return cause.diagnostic_cause_with(map);
        }
        if self.destruction_panic.is_some() {
            return DiagnosticCause::new(
                "command.destruction_panicked",
                "command work panicked during destruction",
            );
        }
        match &self.cleanup {
            Err(error) => {
                return coordinator_cause(
                    error,
                    "command.cleanup_coordinator_panicked",
                    "command cleanup coordinator panicked",
                    "command.cleanup_coordinator_failed",
                    "command cleanup coordinator terminated without a report",
                );
            }
            Ok(report) if !report.is_success() => return report.diagnostic_cause(),
            Ok(_) => {}
        }
        if let Some(reason) = self.interruption_after_work {
            return reason.diagnostic_cause();
        }
        DiagnosticCause::new("command.succeeded", "command completed without failures")
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for CommandReport<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E> SharedCommandReport<T, E> {
    /// Extract a redacted diagnostic cause by projecting a returned work error
    /// with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        (**self).diagnostic_cause_with(map)
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for SharedCommandReport<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        (**self).diagnostic_cause()
    }
}

impl<T, E> CommandFailure<T, E> {
    /// Extract a redacted diagnostic cause by projecting a foreign work error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Report(report) => report.diagnostic_cause_with(map),
            Self::Coordinator(error) => coordinator_cause(
                error,
                "command.coordinator_panicked",
                "command coordinator panicked",
                "command.coordinator_failed",
                "command coordinator terminated without a report",
            ),
        }
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for CommandFailure<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}
