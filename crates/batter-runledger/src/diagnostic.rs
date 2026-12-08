use crate::{JobPhasesRejection, NativeReport, PhasedJobFailure};
use batter_core::{DiagnosticCause, RedactedDiagnostic};

impl RedactedDiagnostic for JobPhasesRejection {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Unsupported => DiagnosticCause::new(
                "runledger.job_phases_unsupported",
                "job execution services do not own the invocation exit",
            ),
            Self::Ended => {
                DiagnosticCause::new("runledger.job_phases_ended", "job invocation already ended")
            }
            Self::Exhausted => DiagnosticCause::new(
                "runledger.job_phases_exhausted",
                "no work time remains before the final-state reserve",
            ),
            Self::Reserve(error) => error.diagnostic_cause(),
        }
    }
}

impl<T, E> PhasedJobFailure<T, E> {
    /// Extract a redacted diagnostic cause by projecting any phase error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(&self, map: impl Fn(&E) -> DiagnosticCause) -> DiagnosticCause {
        match self {
            Self::Rejected(error) => error.diagnostic_cause(),
            Self::Phases(error) => error.diagnostic_cause_with(&map, &map),
        }
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for PhasedJobFailure<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for NativeReport {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.settlement().diagnostic_cause()
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        JobPhasesRejection, PgScopeError, PhasedJobFailure, RequiredIntentError, grants, native,
    };
    use batter_core::{
        ConfigurationError, DiagnosticCause, RedactedDiagnostic, SqlState,
        operation::{OperationOwner, PhasedOperation},
    };
    use runledger_core::jobs::{JobCompletion, JobExecutionError};
    use std::{io, time::Duration};

    #[tokio::test]
    async fn phased_job_failure_with_native_job_execution_error_covers_rejected_and_phases() {
        let rejected: PhasedJobFailure<(), JobExecutionError> =
            PhasedJobFailure::Rejected(JobPhasesRejection::Exhausted);
        assert_eq!(
            rejected.diagnostic_cause().code,
            "runledger.job_phases_exhausted",
            "native JobExecutionError PhasedJobFailure handles Rejected"
        );

        let ctx = OperationOwner::new(Duration::from_secs(5))
            .expect("valid deadline")
            .into_context();
        let phases_err = PhasedOperation::new(
            &ctx,
            Duration::from_millis(200),
            async |_| Err::<(), JobExecutionError>(JobExecutionError::LeaseLost),
            async |_| Ok::<JobCompletion, JobExecutionError>(JobCompletion::success()),
        )
        .expect("valid reserve")
        .start()
        .wait()
        .await
        .expect_err("work phase fails with LeaseLost");
        let failure: PhasedJobFailure<(), JobExecutionError> = PhasedJobFailure::Phases(phases_err);
        assert_eq!(
            failure.diagnostic_cause().code,
            "job.lease_owner_mismatch",
            "native JobExecutionError PhasedJobFailure extracts phase cause"
        );

        struct CustomError;
        let custom: PhasedJobFailure<(), CustomError> =
            PhasedJobFailure::Rejected(JobPhasesRejection::Ended);
        let projected = custom.diagnostic_cause_with(|_| {
            DiagnosticCause::new("custom.job_failed", "custom job failed")
        });
        assert_eq!(
            projected.code, "runledger.job_phases_ended",
            "diagnostic_cause_with handles custom non-RedactedDiagnostic errors"
        );
    }

    #[test]
    fn job_phases_rejection_and_phased_job_failure_classify_causes() {
        assert_eq!(
            JobPhasesRejection::Unsupported.diagnostic_cause().code,
            "runledger.job_phases_unsupported",
            "unsupported cause"
        );
        assert_eq!(
            JobPhasesRejection::Ended.diagnostic_cause().code,
            "runledger.job_phases_ended",
            "ended cause"
        );
        assert_eq!(
            JobPhasesRejection::Exhausted.diagnostic_cause().code,
            "runledger.job_phases_exhausted",
            "exhausted cause"
        );
        let rejected = JobPhasesRejection::Reserve(ConfigurationError::InvalidReserve);
        assert_eq!(
            rejected.diagnostic_cause().code,
            "configuration.invalid_reserve",
            "reserve cause delegates to ConfigurationError"
        );

        let failure: PhasedJobFailure<(), io::Error> = PhasedJobFailure::Rejected(rejected);
        assert_eq!(
            failure.diagnostic_cause().code,
            "configuration.invalid_reserve",
            "PhasedJobFailure delegates to JobPhasesRejection"
        );
    }

    #[test]
    fn reexported_runledger_and_sqlx_errors_implement_redacted_diagnostic() {
        fn assert_impl<T: RedactedDiagnostic>() {}

        assert_impl::<JobPhasesRejection>();
        assert_impl::<PhasedJobFailure<(), io::Error>>();
        assert_impl::<PhasedJobFailure<(), JobExecutionError>>();
        assert_impl::<RequiredIntentError>();
        assert_impl::<grants::RunledgerGrantError>();
        assert_impl::<PgScopeError<io::Error>>();
        assert_impl::<native::postgres::SchemaCompatibilityError>();
        assert_impl::<native::postgres::Error>();
        assert_impl::<native::runtime::Error>();
        assert_impl::<native::runtime::RuntimeShutdownFailure>();
        assert_impl::<native::runtime::RuntimeShutdownReport>();

        let schema = native::postgres::SchemaCompatibilityError::MissingMigrationHistory {
            required_first_migration_version: 202609090001,
        };
        let cause = schema.diagnostic_cause();
        assert_eq!(
            cause.code, "runledger.schema_missing_migration_history",
            "schema compatibility code"
        );
        assert_eq!(cause.sqlstate, None::<SqlState>, "no sqlstate");
        assert_eq!(cause.migration, Some(202609090001), "migration version");
    }
}
