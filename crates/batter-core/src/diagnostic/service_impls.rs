use crate::{
    DiagnosticCause, RedactedDiagnostic,
    service::{DiagnosticOutcome, ServiceOutcome, ServiceReadinessError, ServiceStartError},
    startup::{ApplicationError, InitializationError, StartupCause, StartupError, StartupFailure},
};

use super::coordinator_cause;

impl RedactedDiagnostic for ServiceReadinessError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::DeadlineExceeded => DiagnosticCause::new(
                "service.readiness_deadline_exceeded",
                "service readiness deadline exceeded",
            ),
            Self::StoppedBeforeReady => DiagnosticCause::new(
                "service.stopped_before_ready",
                "service stopped before becoming ready",
            ),
        }
    }
}

impl<R> DiagnosticOutcome<R> {
    /// Extract a redacted diagnostic cause by projecting a completed adapter report with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&R) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Completed(report) => map(report),
            Self::InstallationPanicked(_) => DiagnosticCause::new(
                "service.diagnostics_installation_panicked",
                "service diagnostics installation panicked",
            ),
            Self::TaskFailed(error) => coordinator_cause(
                error,
                "service.diagnostics_task_panicked",
                "service diagnostics task panicked",
                "service.diagnostics_task_failed",
                "service diagnostics task terminated without completing",
            ),
        }
    }
}

impl<R> RedactedDiagnostic for DiagnosticOutcome<R> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(|_| {
            DiagnosticCause::new(
                "service.diagnostics_completed",
                "service diagnostics completed",
            )
        })
    }
}

impl<E> ServiceOutcome<E> {
    /// Extract a redacted diagnostic cause by projecting an initializer application error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::StartupFailed(error) => {
                error.diagnostic_cause_with(|init| init.diagnostic_cause_with(map))
            }
            Self::Shutdown(Err(error)) => error.diagnostic_cause(),
            Self::Shutdown(Ok(success)) => success.report().diagnostic_cause(),
            Self::Coordinator(error) => coordinator_cause(
                error,
                "service.coordinator_panicked",
                "service coordinator panicked",
                "service.coordinator_failed",
                "service coordinator terminated without a report",
            ),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for ServiceOutcome<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<E, R> ServiceStartError<E, R> {
    /// Extract a redacted diagnostic cause by projecting an initializer application error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        if matches!(
            self.completion().readiness(),
            Err(ServiceReadinessError::DeadlineExceeded)
        ) {
            return ServiceReadinessError::DeadlineExceeded.diagnostic_cause();
        }
        if matches!(self.completion().service(), ServiceOutcome::Shutdown(Ok(_))) {
            return match self.completion().readiness() {
                Err(error) => error.diagnostic_cause(),
                Ok(()) => DiagnosticCause::new(
                    "service.startup_output_unavailable",
                    "service startup output unavailable",
                ),
            };
        }
        self.completion().service().diagnostic_cause_with(map)
    }
}

impl<E: RedactedDiagnostic, R> RedactedDiagnostic for ServiceStartError<E, R> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for ApplicationError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "startup.application_failed",
            "application initialization failed",
        )
    }
}

impl<E> InitializationError<E> {
    /// Extract a redacted diagnostic cause by projecting an application error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Application(error) => map(error),
            Self::Signals(error) => error.diagnostic_cause(),
            Self::SignalPolicyAlreadySelected => DiagnosticCause::new(
                "startup.signal_policy_already_selected",
                "startup signal policy was already selected",
            ),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for InitializationError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<E> StartupCause<E> {
    /// Extract a redacted diagnostic cause by projecting an initializer error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Failed(error) => map(error),
            Self::Interrupted(reason) => reason.diagnostic_cause(),
            Self::Draining => DiagnosticCause::new(
                "startup.draining",
                "startup was interrupted by shutdown draining",
            ),
            Self::Panicked(_) => {
                DiagnosticCause::new("startup.panicked", "startup initializer panicked")
            }
            Self::DestructionPanicked => DiagnosticCause::new(
                "startup.destruction_panicked",
                "startup initializer panicked during destruction",
            ),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for StartupCause<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<E> StartupFailure<E> {
    /// Extract a redacted diagnostic cause by projecting an initializer error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        self.cause.diagnostic_cause_with(map)
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for StartupFailure<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<E> StartupError<E> {
    /// Extract a redacted diagnostic cause by projecting an initializer error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Failed(failure) => failure.diagnostic_cause_with(map),
            Self::Coordinator(error) => coordinator_cause(
                error,
                "startup.coordinator_panicked",
                "startup coordinator panicked",
                "startup.coordinator_failed",
                "startup coordinator terminated without a report",
            ),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for StartupError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}
