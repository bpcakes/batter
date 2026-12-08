mod managed_impls;
mod sqlx_impls;
#[cfg(feature = "test-support")]
mod test_support_impls;
#[cfg(test)]
mod tests;
mod verification_impls;

pub use sqlx_impls::{migrate_diagnostic_cause, sqlx_diagnostic_cause};

use crate::{
    CommitUnconfirmed, NonTransactionalMigration, PgAtomicError, PgAtomicUncertainty,
    PgDecisionError, PgDecisionStage, PgProfileError, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgScopeRolledBack, PgSnapshotError, PgTransactionError, SqlxFailure,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic, SqlState, operation::Interruption};

fn prefer_metadata(
    primary: DiagnosticCause,
    fallback: impl FnOnce() -> Option<DiagnosticCause>,
) -> (Option<SqlState>, Option<i64>) {
    if primary.sqlstate.is_some() || primary.migration.is_some() {
        (primary.sqlstate, primary.migration)
    } else if let Some(secondary) = fallback() {
        (secondary.sqlstate, secondary.migration)
    } else {
        (None, None)
    }
}

impl RedactedDiagnostic for SqlxFailure {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        sqlx_diagnostic_cause(self.native())
    }
}

impl RedactedDiagnostic for NonTransactionalMigration {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "sqlx.non_transactional_migration",
            "non-transactional SQLx migrations require explicit driver-replay authorization",
        )
    }
}

impl RedactedDiagnostic for PgProfileError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new("sqlx.profile_error", self.message())
    }
}

impl RedactedDiagnostic for PgTransactionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::TransactionBoundaryLost => DiagnosticCause::new(
                "sqlx.transaction_boundary_lost",
                "PostgreSQL transaction boundary lost",
            ),
            Self::TransactionIsolationChanged => DiagnosticCause::new(
                "sqlx.transaction_isolation_changed",
                "PostgreSQL transaction isolation changed",
            ),
            Self::TransactionAccessChanged => DiagnosticCause::new(
                "sqlx.transaction_access_changed",
                "PostgreSQL transaction access mode changed",
            ),
            Self::Query(failure) => failure.diagnostic_cause(),
        }
    }
}

impl<E> PgScopeError<E> {
    /// Extract a redacted diagnostic cause by projecting a foreign application error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Application(error) => map(error),
            Self::Terminal(error) => error.diagnostic_cause_with(map),
        }
    }
}

impl PgScopeError<sqlx::Error> {
    /// Extract redacted diagnostic metadata from a native SQLx scope error.
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(sqlx_diagnostic_cause)
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for PgScopeError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for PgScopeLoss {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::OperationAbandoned => DiagnosticCause::new(
                "sqlx.scope_abandoned",
                "PostgreSQL scope operation abandoned",
            ),
            Self::Transaction(cause) => cause.diagnostic_cause(),
        }
    }
}

impl<E> PgScopeFailure<E> {
    /// Extract a redacted diagnostic cause by projecting an application error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Transaction(cause) => cause.diagnostic_cause(),
            Self::Recovery {
                application,
                recovery,
            } => {
                let (sqlstate, migration) =
                    prefer_metadata(recovery.diagnostic_cause(), || Some(map(application)));
                DiagnosticCause::new(
                    "sqlx.scope_recovery_failed",
                    "PostgreSQL scope and recovery failed",
                )
                .with_sqlstate(sqlstate)
                .with_migration(migration)
            }
            Self::OperationAbandoned => DiagnosticCause::new(
                "sqlx.scope_abandoned",
                "PostgreSQL scope operation abandoned",
            ),
        }
    }
}

impl PgScopeFailure<sqlx::Error> {
    /// Extract redacted diagnostic metadata when the application error is a native [`sqlx::Error`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(sqlx_diagnostic_cause)
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for PgScopeFailure<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for CommitUnconfirmed {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let inner = self.cause().diagnostic_cause();
        DiagnosticCause::new("sqlx.commit_unconfirmed", "PostgreSQL commit unconfirmed")
            .with_sqlstate(inner.sqlstate)
            .with_migration(inner.migration)
    }
}

impl<T, E> PgAtomicError<T, E> {
    /// Extract a redacted diagnostic cause by projecting a rejected application
    /// error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Begin(cause) => cause.diagnostic_cause(),
            Self::Rejected(error) => map(error),
            Self::Uncertain(uncertainty) => uncertainty.diagnostic_cause_with(map),
        }
    }
}

impl<T> PgAtomicError<T, sqlx::Error> {
    /// Extract value-free, secret-safe diagnostic metadata when the rejected
    /// workflow error is a native [`sqlx::Error`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(sqlx_diagnostic_cause)
    }
}

impl<T> PgAtomicError<T, PgScopeError<sqlx::Error>> {
    /// Extract value-free, secret-safe diagnostic metadata when the rejected
    /// workflow error is a native [`PgScopeError<sqlx::Error>`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(PgScopeError::diagnostic_cause)
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for PgAtomicError<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl<T, E> PgAtomicUncertainty<T, E> {
    /// Extract a redacted diagnostic cause by projecting a retained rejection error with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::CommitUnconfirmed { cause, .. } => {
                let inner = cause.diagnostic_cause();
                DiagnosticCause::new(
                    "sqlx.commit_unconfirmed",
                    "PostgreSQL atomic workflow commit unconfirmed",
                )
                .with_sqlstate(inner.sqlstate)
                .with_migration(inner.migration)
            }
            Self::RollbackUnconfirmed { rejection, cause } => {
                let (sqlstate, migration) =
                    prefer_metadata(cause.diagnostic_cause(), || Some(map(rejection)));
                DiagnosticCause::new(
                    "sqlx.rollback_unconfirmed",
                    "PostgreSQL atomic workflow rollback unconfirmed",
                )
                .with_sqlstate(sqlstate)
                .with_migration(migration)
            }
            Self::ScopeLost { result, cause } => {
                let (sqlstate, migration) =
                    prefer_metadata(cause.diagnostic_cause(), || result.as_ref().err().map(map));
                DiagnosticCause::new("sqlx.scope_lost", "PostgreSQL atomic workflow scope lost")
                    .with_sqlstate(sqlstate)
                    .with_migration(migration)
            }
        }
    }
}

impl<T> PgAtomicUncertainty<T, sqlx::Error> {
    /// Extract redacted diagnostic metadata when the retained rejection is a native [`sqlx::Error`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(sqlx_diagnostic_cause)
    }
}

impl<T> PgAtomicUncertainty<T, PgScopeError<sqlx::Error>> {
    /// Extract redacted diagnostic metadata when the retained rejection is a [`PgScopeError<sqlx::Error>`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(PgScopeError::diagnostic_cause)
    }
}

impl<T, E: RedactedDiagnostic> RedactedDiagnostic for PgAtomicUncertainty<T, E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}

impl RedactedDiagnostic for PgScopeRolledBack {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "sqlx.scope_rolled_back",
            "PostgreSQL transaction already rolled back after scope rejection",
        )
    }
}

impl RedactedDiagnostic for PgDecisionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Arguments(failure) => {
                let inner = failure.diagnostic_cause();
                DiagnosticCause::new(
                    "sqlx.decision_arguments_failed",
                    "PostgreSQL decision read failed to encode arguments before sending",
                )
                .with_sqlstate(inner.sqlstate)
                .with_migration(inner.migration)
            }
            Self::Acquisition(failure) => {
                let inner = failure.diagnostic_cause();
                DiagnosticCause::new(
                    "sqlx.decision_acquisition_failed",
                    "PostgreSQL decision read failed to acquire a connection before sending",
                )
                .with_sqlstate(inner.sqlstate)
                .with_migration(inner.migration)
            }
            Self::Statement(failure) => {
                let inner = failure.diagnostic_cause();
                DiagnosticCause::new(
                    "sqlx.decision_statement_failed",
                    "PostgreSQL decision read failed after connection acquisition; outcome is unknown",
                )
                .with_sqlstate(inner.sqlstate)
                .with_migration(inner.migration)
            }
            Self::StatementCacheDisabled => DiagnosticCause::new(
                "sqlx.decision_statement_cache_disabled",
                "PostgreSQL decision read requires the statement cache",
            ),
            Self::NoCommand => DiagnosticCause::new(
                "sqlx.decision_no_command",
                "PostgreSQL decision query contained no SQL command",
            ),
            Self::MultipleRows => DiagnosticCause::new(
                "sqlx.decision_multiple_rows",
                "PostgreSQL decision single-row query returned multiple rows",
            ),
            Self::Interrupted {
                reason: Interruption::Cancelled,
                stage: PgDecisionStage::Acquisition,
            } => DiagnosticCause::new(
                "sqlx.decision_cancelled_before_send",
                "PostgreSQL decision read cancelled before its statement was sent",
            ),
            Self::Interrupted {
                reason: Interruption::DeadlineExceeded,
                stage: PgDecisionStage::Acquisition,
            } => DiagnosticCause::new(
                "sqlx.decision_deadline_before_send",
                "PostgreSQL decision read exceeded its deadline before its statement was sent",
            ),
            Self::Interrupted {
                reason: Interruption::Cancelled,
                stage: PgDecisionStage::Statement,
            } => DiagnosticCause::new(
                "sqlx.decision_cancelled_in_flight",
                "PostgreSQL decision read cancelled after its statement may have been sent",
            ),
            Self::Interrupted {
                reason: Interruption::DeadlineExceeded,
                stage: PgDecisionStage::Statement,
            } => DiagnosticCause::new(
                "sqlx.decision_deadline_in_flight",
                "PostgreSQL decision read exceeded its deadline after its statement may have been sent",
            ),
        }
    }
}

impl<E> PgSnapshotError<E> {
    /// Extract a redacted diagnostic cause by projecting an inspection error with `map`.
    /// For [`Self::Cleanup`], selects `(sqlstate, migration)` atomically from cleanup first, then inspection.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Inspection(error) => map(error),
            Self::Transaction(error) => error.diagnostic_cause(),
            Self::Cleanup {
                inspection,
                cleanup,
            } => {
                let (sqlstate, migration) =
                    prefer_metadata(cleanup.diagnostic_cause(), || Some(map(inspection)));
                DiagnosticCause::new(
                    "sqlx.snapshot_cleanup_failed",
                    "PostgreSQL snapshot cleanup failed",
                )
                .with_sqlstate(sqlstate)
                .with_migration(migration)
            }
        }
    }
}

impl PgSnapshotError<sqlx::Error> {
    /// Extract value-free, secret-safe diagnostic metadata when the inspection
    /// error is a native [`sqlx::Error`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(sqlx_diagnostic_cause)
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for PgSnapshotError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}
