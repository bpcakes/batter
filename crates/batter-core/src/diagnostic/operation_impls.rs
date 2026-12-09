use crate::{
    ConfigurationError, DiagnosticCause, PanicPayloadBusy, RedactedDiagnostic, RegistrationError,
    command::CommandCause,
    operation::{
        FailedPhasedReport, Interruption, NotStarted, OperationError, PhaseFailure, PhasedFailure,
        TrackedOperationError,
    },
};

use super::coordinator_cause;

impl RedactedDiagnostic for ConfigurationError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Zero(_) => DiagnosticCause::new(
                "configuration.zero",
                "configuration value must be greater than zero",
            ),
            Self::TooLarge(_) => DiagnosticCause::new(
                "configuration.too_large",
                "configuration value is too large",
            ),
            Self::InvalidBackoff => DiagnosticCause::new(
                "configuration.invalid_backoff",
                "maximum backoff must be at least the initial backoff",
            ),
            Self::InvalidReserve => DiagnosticCause::new(
                "configuration.invalid_reserve",
                "finalization reserve must leave positive work time",
            ),
            Self::InvalidHealthTiming => DiagnosticCause::new(
                "configuration.invalid_health_timing",
                "health maximum age must cover delay, probe budget and scheduling margin",
            ),
        }
    }
}

impl RedactedDiagnostic for RegistrationError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::InvalidName => {
                DiagnosticCause::new("registration.invalid_name", "invalid component name")
            }
            Self::Duplicate(_) => DiagnosticCause::new(
                "registration.duplicate_name",
                "component name is already registered",
            ),
        }
    }
}

impl RedactedDiagnostic for PanicPayloadBusy {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "panic.payload_busy",
            "panic payload is already being inspected",
        )
    }
}

impl RedactedDiagnostic for Interruption {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Cancelled => DiagnosticCause::new(
                "operation.cancelled",
                "operation cancelled; external outcome may be unknown",
            ),
            Self::DeadlineExceeded => DiagnosticCause::new(
                "operation.deadline_exceeded",
                "operation deadline exceeded; external outcome may be unknown",
            ),
        }
    }
}

impl<E> OperationError<E> {
    /// Extract a redacted diagnostic cause by projecting a foreign inner error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Failed(error) => map(error),
            Self::Interrupted(reason) => reason.diagnostic_cause(),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for OperationError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for NotStarted {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self.reason() {
            Interruption::Cancelled => DiagnosticCause::new(
                "operation.not_started_cancelled",
                "operation was not started because its context was cancelled",
            ),
            Interruption::DeadlineExceeded => DiagnosticCause::new(
                "operation.not_started_deadline_exceeded",
                "operation was not started because its deadline was exceeded",
            ),
        }
    }
}

impl<E> TrackedOperationError<E> {
    /// Extract a redacted diagnostic cause by projecting the failed inner error
    /// with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::NotStarted(proof) => proof.diagnostic_cause(),
            Self::Interrupted(reason) => reason.diagnostic_cause(),
            Self::Failed(error) => map(error),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for TrackedOperationError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E> PhaseFailure<T, E> {
    /// Extract a redacted diagnostic cause by projecting a returned error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self.returned_result() {
            Err(CommandCause::Panicked(_)) => {
                DiagnosticCause::new("operation.phase_panicked", "operation phase panicked")
            }
            Err(cause) => cause.diagnostic_cause_with(map),
            Ok(_) if self.destruction_panic().is_some() => DiagnosticCause::new(
                "operation.phase_destruction_panicked",
                "operation phase panicked during destruction",
            ),
            Ok(_) => match self.interruption_after_return() {
                Some(reason) => reason.diagnostic_cause(),
                None => DiagnosticCause::new("operation.phase_failed", "operation phase failed"),
            },
        }
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for PhaseFailure<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E, U, F> FailedPhasedReport<T, E, U, F> {
    /// Extract a redacted diagnostic cause by projecting phase errors with
    /// `map_work` and `map_finalization`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map_work: impl FnOnce(&E) -> DiagnosticCause,
        map_finalization: impl FnOnce(&F) -> DiagnosticCause,
    ) -> DiagnosticCause {
        if let Err(failure) = self.work().classify() {
            return failure.diagnostic_cause_with(map_work);
        }
        if let Err(failure) = self.finalization().classify() {
            return failure.diagnostic_cause_with(map_finalization);
        }
        DiagnosticCause::new("operation.phased_failed", "phased operation failed")
    }
}

impl<T, E: RedactedDiagnostic, U, F: RedactedDiagnostic> RedactedDiagnostic
    for FailedPhasedReport<T, E, U, F>
{
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(
            RedactedDiagnostic::diagnostic_cause,
            RedactedDiagnostic::diagnostic_cause,
        )
    }
}

impl<T, E, U, F> PhasedFailure<T, E, U, F> {
    /// Extract a redacted diagnostic cause by projecting phase errors with
    /// `map_work` and `map_finalization`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map_work: impl FnOnce(&E) -> DiagnosticCause,
        map_finalization: impl FnOnce(&F) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Report(report) => report.diagnostic_cause_with(map_work, map_finalization),
            Self::Coordinator(error) => coordinator_cause(
                error,
                "operation.phased_coordinator_panicked",
                "phase coordinator panicked",
                "operation.phased_coordinator_failed",
                "phase coordinator terminated without a report",
            ),
        }
    }
}

impl<T, E: RedactedDiagnostic, U, F: RedactedDiagnostic> RedactedDiagnostic
    for PhasedFailure<T, E, U, F>
{
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(
            RedactedDiagnostic::diagnostic_cause,
            RedactedDiagnostic::diagnostic_cause,
        )
    }
}
