use super::sqlx_diagnostic_cause;
use crate::test_support::{
    AcquisitionFailure, AmbientHostAddress, BodyFailure, FixtureError, FixtureReport,
    LeaseDatabaseMismatch,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic};

impl RedactedDiagnostic for LeaseDatabaseMismatch {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "sqlx.fixture_lease_database_mismatch",
            "fixture lease URL does not select the leased database",
        )
    }
}

impl RedactedDiagnostic for AmbientHostAddress {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "sqlx.fixture_ambient_host_address",
            "unset PGHOSTADDR before running PostgreSQL fixtures",
        )
    }
}

impl RedactedDiagnostic for FixtureError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::InvalidBudget => {
                DiagnosticCause::new("sqlx.fixture_invalid_budget", "fixture budget is invalid")
            }
            Self::BatchCapacity => DiagnosticCause::new(
                "sqlx.fixture_batch_capacity",
                "fixture batch exceeded capacity",
            ),
            Self::UnknownTemplate => DiagnosticCause::new(
                "sqlx.fixture_unknown_template",
                "requested fixture template is unknown",
            ),
            Self::Harness(_) => DiagnosticCause::new(
                "sqlx.fixture_harness_failed",
                "PostgreSQL fixture harness failed",
            ),
            Self::Acquisition(_) => DiagnosticCause::new(
                "sqlx.fixture_acquisition_failed",
                "PostgreSQL fixture acquisition failed",
            ),
            Self::AcquisitionStopped => DiagnosticCause::new(
                "sqlx.fixture_acquisition_stopped",
                "PostgreSQL fixture acquisition stopped before completing",
            ),
            Self::PoolAcquire(error) => sqlx_diagnostic_cause(error),
            Self::Connect {
                source,
                cleanup: Some(_),
            } => {
                let inner = sqlx_diagnostic_cause(source);
                DiagnosticCause::new(
                    "sqlx.fixture_connect_and_cleanup_failed",
                    "fixture pool acquisition and cleanup failed",
                )
                .with_sqlstate(inner.sqlstate)
                .with_migration(inner.migration)
            }
            Self::Connect {
                source,
                cleanup: None,
            }
            | Self::Observe(source) => sqlx_diagnostic_cause(source),
            Self::ObservationTimeout => DiagnosticCause::new(
                "sqlx.fixture_observation_timeout",
                "PostgreSQL fixture session observation timed out",
            ),
            Self::ObservationTarget => DiagnosticCause::new(
                "sqlx.fixture_observation_target",
                "PostgreSQL fixture observation target was unavailable",
            ),
        }
    }
}

impl RedactedDiagnostic for AcquisitionFailure {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Native(_) => DiagnosticCause::new(
                "sqlx.fixture_acquisition_failed",
                "fixture acquisition failed",
            ),
            Self::Task(error) => error.diagnostic_cause(),
            Self::Configuration(error) => sqlx_diagnostic_cause(error),
        }
    }
}

impl<E> BodyFailure<E> {
    /// Extract a redacted diagnostic cause by projecting a returned body error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Returned(error) => map(error),
            Self::Task(error) => error.diagnostic_cause(),
        }
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for BodyFailure<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for FixtureReport<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E> FixtureReport<T, E> {
    /// Extract the first failure's redacted diagnostic cause, projecting a returned body error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        if let Err(error) = &self.body {
            return error.diagnostic_cause_with(map);
        }
        if let Some(error) = self
            .acquisitions
            .iter()
            .find_map(|item| item.as_ref().err())
        {
            return error.diagnostic_cause();
        }
        for database in &self.databases {
            if let Some(error) = database.pool_failures.first() {
                return sqlx_diagnostic_cause(error);
            }
            if let Some(error) = database.observation_failures.first() {
                return error.diagnostic_cause();
            }
            if let Err(error) = &database.result {
                return error.diagnostic_cause();
            }
        }
        if let Err(error) = &self.drain {
            return error.diagnostic_cause();
        }
        DiagnosticCause::new(
            "sqlx.fixture_succeeded",
            "fixture completed without failures",
        )
    }
}
