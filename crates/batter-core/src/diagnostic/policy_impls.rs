use crate::{
    DiagnosticCause, RedactedDiagnostic,
    admission::{AdmissionError, BlockingError, BulkheadError},
    operation::Interruption,
    periodic::{PeriodicFailure, PeriodicInitializationExpired},
    readiness::ReadinessConditionError,
    retry::{RetryError, RetryExecutionError},
    settings::{RedactedError, SettingsError},
};

impl RedactedDiagnostic for AdmissionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Overloaded => {
                DiagnosticCause::new("admission.overloaded", "concurrency capacity exhausted")
            }
            Self::Closed => {
                DiagnosticCause::new("admission.closed", "concurrency admission is closed")
            }
            Self::Interrupted(Interruption::Cancelled) => DiagnosticCause::new(
                "admission.cancelled",
                "concurrency admission was cancelled before work started",
            ),
            Self::Interrupted(Interruption::DeadlineExceeded) => DiagnosticCause::new(
                "admission.deadline_exceeded",
                "concurrency admission exceeded deadline before work started",
            ),
        }
    }
}

impl<E> BulkheadError<E> {
    /// Extract a redacted diagnostic cause by projecting an operation error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::NotAdmitted(error) => error.diagnostic_cause(),
            Self::Operation(error) => error.diagnostic_cause_with(map),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for BulkheadError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for BlockingError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::NotAdmitted(error) => error.diagnostic_cause(),
            Self::NotStarted => DiagnosticCause::new(
                "blocking.not_started",
                "blocking work was dropped unstarted because its runtime is shutting down",
            ),
            Self::Abandoned(Interruption::Cancelled) => DiagnosticCause::new(
                "blocking.abandoned_cancelled",
                "stopped waiting for blocking work after cancellation",
            ),
            Self::Abandoned(Interruption::DeadlineExceeded) => DiagnosticCause::new(
                "blocking.abandoned_deadline_exceeded",
                "stopped waiting for blocking work after deadline exceeded",
            ),
            Self::Panicked(_) => {
                DiagnosticCause::new("blocking.panicked", "blocking work panicked")
            }
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for PeriodicFailure<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Recoverable(error) | Self::Fatal(error) => error.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for PeriodicInitializationExpired {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "periodic.initialization_expired",
            "periodic component did not complete a successful run within its initialization allowance",
        )
    }
}

impl RedactedDiagnostic for ReadinessConditionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::InvalidName => {
                DiagnosticCause::new("readiness.invalid_name", "invalid readiness condition name")
            }
        }
    }
}

impl<E> RetryError<E> {
    /// Extract a redacted diagnostic cause by projecting a foreign stopped error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Stopped { error, .. } => map(error),
            Self::Interrupted { reason, .. } => reason.diagnostic_cause(),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for RetryError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<E> RetryExecutionError<E> {
    /// Extract a redacted diagnostic cause by projecting a foreign stopped error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Stopped { error, .. } => map(error),
            Self::Interrupted { reason, .. } => reason.diagnostic_cause(),
            Self::AttemptDeadlineExceeded { .. } => DiagnosticCause::new(
                "retry.attempt_deadline_exceeded",
                "retry attempt deadline exceeded",
            ),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for RetryExecutionError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<E> RedactedDiagnostic for RedactedError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(settings_reason_code(self.reason()), self.reason())
    }
}

impl RedactedDiagnostic for SettingsError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(settings_reason_code(self.reason()), self.reason())
    }
}

fn settings_reason_code(reason: &'static str) -> &'static str {
    match reason {
        "missing value" => "settings.missing_value",
        "duplicate key" => "settings.duplicate_key",
        "unknown key" => "settings.unknown_key",
        "cannot open" | "cannot read" => "settings.source_io_failed",
        "byte limit exceeded" | "byte limit overflow" => "settings.byte_limit_exceeded",
        "non-UTF-8 source" | "non-Unicode value" => "settings.invalid_encoding",
        "expected KEY=VALUE"
        | "invalid key syntax"
        | "invalid value syntax"
        | "unmatched quotes"
        | "invalid unquoted value" => "settings.invalid_syntax",
        "expected unsigned decimal integer"
        | "integer overflow"
        | "outside permitted bounds"
        | "duration bound overflow" => "settings.invalid_value",
        _ => "settings.invalid",
    }
}
