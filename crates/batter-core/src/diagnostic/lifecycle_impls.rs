use crate::{
    DiagnosticCause, RedactedDiagnostic,
    lifecycle::{
        EmptySupervisorError, Fatal, ManagedFailure, ProcessAdmissionError, ProcessTaskError,
        SharedShutdownReport, ShutdownCause, ShutdownFailure, ShutdownReport,
        SignalRegistrationError, TaskOutcome,
    },
};
use std::error::Error;

use super::coordinator_cause;

impl RedactedDiagnostic for ShutdownReport {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        if self.is_success() {
            return DiagnosticCause::new("shutdown.clean", "process shutdown completed cleanly");
        }
        if self.cause == ShutdownCause::EmptySupervisor {
            return DiagnosticCause::new(
                "shutdown.empty_supervisor",
                "supervisor started with no critical component",
            );
        }
        if !self.unjoined.is_empty() {
            return DiagnosticCause::new(
                "shutdown.tasks_unjoined",
                "supervised tasks did not join before shutdown completed",
            );
        }
        if self.managed.iter().any(|record| !record.outcome.finished) {
            return DiagnosticCause::new(
                "shutdown.managed_pending",
                "managed component settlement remained pending at shutdown",
            );
        }
        if self
            .managed
            .iter()
            .any(|record| !record.outcome.is_success())
        {
            return DiagnosticCause::new(
                "shutdown.managed_failed",
                "managed component did not settle cleanly",
            );
        }
        if let Some(task) = self
            .tasks
            .iter()
            .find(|task| task.outcome != TaskOutcome::Stopped)
        {
            return task_outcome_cause(task.outcome);
        }
        if !self.abort_requested.is_empty() {
            return DiagnosticCause::new(
                "shutdown.forced_abort",
                "supervised tasks required forced abort during shutdown",
            );
        }
        self.cleanup.diagnostic_cause()
    }
}

fn task_outcome_cause(outcome: TaskOutcome) -> DiagnosticCause {
    match outcome {
        TaskOutcome::Panicked => {
            DiagnosticCause::new("shutdown.task_panicked", "supervised task panicked")
        }
        TaskOutcome::Failed => {
            DiagnosticCause::new("shutdown.task_failed", "supervised task failed")
        }
        TaskOutcome::UnexpectedExit => DiagnosticCause::new(
            "shutdown.task_unexpected_exit",
            "supervised task exited unexpectedly",
        ),
        TaskOutcome::Aborted => {
            DiagnosticCause::new("shutdown.task_aborted", "supervised task was aborted")
        }
        TaskOutcome::Completed => DiagnosticCause::new(
            "shutdown.task_completed_early",
            "supervised task completed before shutdown",
        ),
        TaskOutcome::Stopped => {
            DiagnosticCause::new("shutdown.clean", "process shutdown completed cleanly")
        }
    }
}

impl RedactedDiagnostic for SharedShutdownReport {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        (**self).diagnostic_cause()
    }
}

impl RedactedDiagnostic for EmptySupervisorError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "shutdown.empty_supervisor",
            "supervisor started with no registered component or process capacity",
        )
    }
}

impl RedactedDiagnostic for ShutdownFailure {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Report(report) => report.diagnostic_cause(),
            Self::Coordinator(error) => coordinator_cause(
                error,
                "shutdown.coordinator_panicked",
                "shutdown coordinator panicked",
                "shutdown.coordinator_failed",
                "shutdown coordinator terminated without a report",
            ),
        }
    }
}

impl RedactedDiagnostic for ManagedFailure {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Failed(_) => {
                DiagnosticCause::new("managed.application_failed", "managed component failed")
            }
            Self::Panicked(_) => {
                DiagnosticCause::new("managed.panicked", "managed component panicked")
            }
            Self::Coordinator(error) => coordinator_cause(
                error,
                "managed.coordinator_panicked",
                "managed component coordinator panicked",
                "managed.coordinator_failed",
                "managed component coordinator terminated without a report",
            ),
        }
    }
}

impl RedactedDiagnostic for ProcessAdmissionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::NotRunning => {
                DiagnosticCause::new("process.not_running", "process driver has not started")
            }
            Self::NotReady => DiagnosticCause::new("process.not_ready", "process is not ready"),
            Self::Closed => DiagnosticCause::new("process.closed", "process admission is closed"),
            Self::Full => {
                DiagnosticCause::new("process.full", "process work capacity is exhausted")
            }
            Self::InvalidName(error) => error.diagnostic_cause(),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for Fatal<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.0.diagnostic_cause()
    }
}

impl<E: Error + 'static> ProcessTaskError<E> {
    /// Extract a redacted diagnostic cause by projecting a foreign task error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Failed(error) => map(error),
            Self::Terminated => DiagnosticCause::new(
                "process.task_terminated",
                "process task terminated without a typed result",
            ),
        }
    }
}

impl<E: Error + RedactedDiagnostic + 'static> RedactedDiagnostic for ProcessTaskError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for SignalRegistrationError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Install(_) => DiagnosticCause::new(
                "signal.install_failed",
                "Unix shutdown signal installation failed",
            ),
            Self::Registration(error) => error.diagnostic_cause(),
        }
    }
}
