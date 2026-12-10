mod migrations_impls;
#[cfg(test)]
pub(crate) mod tests;

use crate::{
    CommitUnconfirmed, Error, IntentConflict, QueryError, RequiredIntentError, RollbackFailure,
    grants::RunledgerGrantError,
    jobs::{
        JobDefinitionCatalogSyncError, JobEnqueueIntentPromotionError,
        NonRequeueableJobStatusError, ReapExpiredLeaseCleanupError,
        ReapExpiredLeaseCleanupOperation, ReapExpiredLeaseDeferredError, WorkflowRunHandleError,
    },
};
use batter_core::{DiagnosticCause, RedactedDiagnostic, SqlState};
use batter_sqlx::sqlx_diagnostic_cause;

const MAX_DIAGNOSTIC_DEPTH: usize = 8;

fn prefer_primary_metadata(
    primary: DiagnosticCause,
    fallback: DiagnosticCause,
) -> (Option<SqlState>, Option<i64>) {
    if primary.sqlstate.is_some() || primary.migration.is_some() {
        (primary.sqlstate, primary.migration)
    } else {
        (fallback.sqlstate, fallback.migration)
    }
}

/// Forwards library-vetted or trusted caller-supplied `code`/`client_message` labels
/// alongside validated SQLSTATE and migration metadata.
impl RedactedDiagnostic for QueryError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let native = self
            .source_arc()
            .map(|source| sqlx_diagnostic_cause(&source));
        let sqlstate = self
            .sqlstate()
            .and_then(SqlState::parse)
            .or_else(|| native.and_then(|cause| cause.sqlstate));
        let migration = native.and_then(|cause| cause.migration);
        DiagnosticCause::new(self.code(), self.client_message())
            .with_sqlstate(sqlstate)
            .with_migration(migration)
    }
}

impl RedactedDiagnostic for CommitUnconfirmed {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let native = sqlx_diagnostic_cause(self.sqlx_error());
        DiagnosticCause::new(Self::CODE, Self::CLIENT_MESSAGE)
            .with_sqlstate(native.sqlstate)
            .with_migration(native.migration)
    }
}

impl RedactedDiagnostic for RollbackFailure {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        rollback_failure_cause(self, MAX_DIAGNOSTIC_DEPTH)
    }
}

impl RedactedDiagnostic for Error {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        error_cause(self, MAX_DIAGNOSTIC_DEPTH)
    }
}

fn rollback_failure_cause(failure: &RollbackFailure, remaining: usize) -> DiagnosticCause {
    if remaining == 0 {
        return DiagnosticCause::new(
            "runledger.rollback_failed",
            "Runledger operation failed and rollback failed",
        );
    }
    let operation = error_cause(&failure.operation, remaining - 1);
    let rollback = sqlx_diagnostic_cause(&failure.rollback);
    let (sqlstate, migration) = prefer_primary_metadata(operation, rollback);
    DiagnosticCause::new(
        "runledger.rollback_failed",
        "Runledger operation failed and rollback failed",
    )
    .with_sqlstate(sqlstate)
    .with_migration(migration)
}

fn error_cause(error: &Error, remaining: usize) -> DiagnosticCause {
    match error {
        Error::ConfigError(_) => DiagnosticCause::new(
            "runledger.config_error",
            "Runledger PostgreSQL configuration is invalid",
        ),
        Error::ConnectionError(_) => DiagnosticCause::new(
            "runledger.connection_error",
            "Runledger PostgreSQL connection failed",
        ),
        Error::MigrationError(_) => DiagnosticCause::new(
            "runledger.migration_error",
            "Runledger PostgreSQL migration failed",
        ),
        Error::QueryError(error) => error.diagnostic_cause(),
        Error::CommitUnconfirmed(error) => error.diagnostic_cause(),
        Error::RollbackFailure(error) => rollback_failure_cause(error, remaining),
    }
}

impl RedactedDiagnostic for IntentConflict {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.intent_conflict",
            "required enqueue intent is conflicted",
        )
    }
}

impl RedactedDiagnostic for RequiredIntentError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Conflict(error) => error.diagnostic_cause(),
            Self::Storage(error) => error.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for RunledgerGrantError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::EmptySelection => DiagnosticCause::new(
                "runledger.grants_empty_selection",
                "Runledger grant selection must not be empty",
            ),
            Self::Declaration(error) => error.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for JobDefinitionCatalogSyncError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::ActiveScheduleForAbsentJobType(_) => DiagnosticCause::new(
                "runledger.catalog_sync_active_schedule_absent_job_type",
                "active schedule references an absent catalog job type",
            ),
            Self::ActiveScheduleForDisabledJobType(_) => DiagnosticCause::new(
                "runledger.catalog_sync_active_schedule_disabled_job_type",
                "active schedule references a disabled catalog job type",
            ),
            Self::CriticalSectionTimeoutFailure(error)
            | Self::ScheduleLockFailure(error)
            | Self::DefinitionLockFailure(error)
            | Self::ScheduleCheckFailure(error)
            | Self::ValidationFailure(error)
            | Self::DefinitionInspectFailure(error)
            | Self::DefinitionSyncFailure { source: error, .. }
            | Self::DisableAbsentFailure(error) => error.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for NonRequeueableJobStatusError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.job_status_not_requeueable",
            "job status cannot be compare-and-requeued",
        )
    }
}

impl RedactedDiagnostic for WorkflowRunHandleError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Storage(error) => error.diagnostic_cause(),
            Self::NotFound => {
                DiagnosticCause::new("runledger.workflow_not_found", "workflow run was not found")
            }
            Self::ResultNotDeclared => DiagnosticCause::new(
                "runledger.workflow_result_not_declared",
                "workflow run does not declare a result step",
            ),
            Self::ResultMissing => DiagnosticCause::new(
                "runledger.workflow_result_missing",
                "workflow run result step output is missing",
            ),
            Self::UnsuccessfulTerminal { .. } => DiagnosticCause::new(
                "runledger.workflow_unsuccessful",
                "workflow run ended in an unsuccessful terminal state",
            ),
            Self::Timeout => DiagnosticCause::new(
                "runledger.workflow_timeout",
                "timed out waiting for workflow run completion",
            ),
        }
    }
}

impl RedactedDiagnostic for ReapExpiredLeaseDeferredError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let sqlstate = self.sqlstate.as_deref().and_then(SqlState::parse);
        DiagnosticCause::new(
            "runledger.reap_expired_lease_deferred",
            "expired lease transition deferred due to database error",
        )
        .with_sqlstate(sqlstate)
    }
}

impl RedactedDiagnostic for ReapExpiredLeaseCleanupError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self.operation {
            ReapExpiredLeaseCleanupOperation::WorkflowActiveClaims => DiagnosticCause::new(
                "runledger.reap_cleanup_workflow_active_claims_failed",
                "post-commit workflow active-claim cleanup failed",
            ),
            ReapExpiredLeaseCleanupOperation::ExecutionResourceClaims => DiagnosticCause::new(
                "runledger.reap_cleanup_execution_resource_claims_failed",
                "post-commit execution-resource-claim cleanup failed",
            ),
        }
    }
}

impl RedactedDiagnostic for JobEnqueueIntentPromotionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.intent_promotion_failed",
            "job enqueue intent promotion failed",
        )
    }
}
