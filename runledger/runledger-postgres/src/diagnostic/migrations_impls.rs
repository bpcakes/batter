use super::prefer_primary_metadata;
use crate::{
    MigrationCleanupError, MigrationLockTimeout, OnlineIndexExecutionError, OnlineIndexPhase,
    OnlineIndexProblem, OnlineIndexRollbackError, SchemaCompatibilityError,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic};
use batter_sqlx::{PgSnapshotError, migrate_diagnostic_cause, sqlx_diagnostic_cause};

const MAX_DIAGNOSTIC_DEPTH: usize = 8;

impl RedactedDiagnostic for SchemaCompatibilityError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        schema_compatibility_cause(self, MAX_DIAGNOSTIC_DEPTH)
    }
}

fn schema_compatibility_cause(
    error: &SchemaCompatibilityError,
    remaining: usize,
) -> DiagnosticCause {
    if remaining == 0 {
        return DiagnosticCause::new(
            "runledger.schema_incompatible",
            "Runledger schema compatibility check failed",
        );
    }
    match error {
        SchemaCompatibilityError::Query(inner) => sqlx_diagnostic_cause(inner),
        SchemaCompatibilityError::Snapshot(snapshot) => {
            snapshot_cause(snapshot.as_ref(), remaining - 1)
        }
        SchemaCompatibilityError::MissingMigrationHistory {
            required_first_migration_version,
        } => DiagnosticCause::new(
            "runledger.schema_missing_migration_history",
            "Runledger migration history table is missing",
        )
        .with_migration(Some(*required_first_migration_version)),
        SchemaCompatibilityError::LegacyIdempotencySnapshotsMissing { .. } => DiagnosticCause::new(
            "runledger.schema_legacy_idempotency_snapshots_missing",
            "Runledger idempotency cutover requires enqueue request snapshots for keyed rows",
        ),
        SchemaCompatibilityError::WorkflowJobLinkExpandInvalid { .. } => DiagnosticCause::new(
            "runledger.schema_workflow_job_link_invalid",
            "Runledger workflow job link expand schema state is invalid",
        ),
        SchemaCompatibilityError::WorkflowJobLinkExpandTriggersInvalid { .. } => {
            DiagnosticCause::new(
                "runledger.schema_workflow_job_link_triggers_invalid",
                "Runledger workflow job link expand triggers are invalid",
            )
        }
        SchemaCompatibilityError::Incompatible(inner) => migrate_diagnostic_cause(inner),
        SchemaCompatibilityError::MigrationUnlock(inner) => {
            let cause = migrate_diagnostic_cause(inner);
            DiagnosticCause::new(
                "runledger.migration_unlock_failed",
                "Runledger schema migration lock could not be released",
            )
            .with_sqlstate(cause.sqlstate)
            .with_migration(cause.migration)
        }
        SchemaCompatibilityError::MigrationCleanup(inner) => {
            migration_cleanup_cause(inner, remaining - 1)
        }
        SchemaCompatibilityError::MigrationLockTimeout(inner) => inner.diagnostic_cause(),
        SchemaCompatibilityError::OnlineIndexExecution(inner) => {
            online_index_execution_cause(inner, remaining - 1)
        }
        SchemaCompatibilityError::OnlineIndexRollback(inner) => {
            online_index_rollback_cause(inner, remaining - 1)
        }
        SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(inner) => {
            inner.diagnostic_cause()
        }
        SchemaCompatibilityError::OnlineIndex { problem, .. } => {
            online_index_problem_cause(*problem)
        }
    }
}

fn snapshot_cause(
    snapshot: &PgSnapshotError<SchemaCompatibilityError>,
    remaining: usize,
) -> DiagnosticCause {
    match snapshot {
        PgSnapshotError::Inspection(inner) => schema_compatibility_cause(inner, remaining),
        PgSnapshotError::Transaction(error) => error.diagnostic_cause(),
        PgSnapshotError::Cleanup {
            inspection,
            cleanup,
        } => {
            let cleanup_cause = cleanup.diagnostic_cause();
            let (sqlstate, migration) =
                if cleanup_cause.sqlstate.is_some() || cleanup_cause.migration.is_some() {
                    (cleanup_cause.sqlstate, cleanup_cause.migration)
                } else {
                    let inspection_cause = schema_compatibility_cause(inspection, remaining);
                    (inspection_cause.sqlstate, inspection_cause.migration)
                };
            DiagnosticCause::new(
                "sqlx.snapshot_cleanup_failed",
                "PostgreSQL snapshot cleanup failed",
            )
            .with_sqlstate(sqlstate)
            .with_migration(migration)
        }
    }
}

fn online_index_problem_cause(problem: OnlineIndexProblem) -> DiagnosticCause {
    match problem {
        OnlineIndexProblem::Missing => DiagnosticCause::new(
            "runledger.online_index_missing",
            "Runledger online index is missing although its migration is applied",
        ),
        OnlineIndexProblem::Invalid => DiagnosticCause::new(
            "runledger.online_index_invalid",
            "Runledger online index is marked INVALID",
        ),
        OnlineIndexProblem::DefinitionMismatch => DiagnosticCause::new(
            "runledger.online_index_definition_mismatch",
            "Runledger online index definition does not match the bundled release",
        ),
        OnlineIndexProblem::StatementNotEmbedded => DiagnosticCause::new(
            "runledger.online_index_statement_not_embedded",
            "Runledger bundled migration SQL does not match its declared online index",
        ),
        OnlineIndexProblem::BuildInProgress => DiagnosticCause::new(
            "runledger.online_index_build_in_progress",
            "Runledger online index build may be in progress in another session",
        ),
        OnlineIndexProblem::ChangedDuringRepair => DiagnosticCause::new(
            "runledger.online_index_changed_during_repair",
            "Runledger online index changed identity before repair",
        ),
        OnlineIndexProblem::ExternalCannotAdopt => DiagnosticCause::new(
            "runledger.online_index_external_cannot_adopt",
            "Runledger online index already exists and cannot be adopted externally",
        ),
    }
}

fn migration_cleanup_cause(error: &MigrationCleanupError, remaining: usize) -> DiagnosticCause {
    let operation = schema_compatibility_cause(error.operation_error(), remaining);
    if operation.code == crate::CommitUnconfirmed::CODE {
        return operation;
    }
    let unlock = migrate_diagnostic_cause(error.unlock_error());
    let (sqlstate, migration) = prefer_primary_metadata(operation, unlock);
    DiagnosticCause::new(
        "runledger.migration_cleanup_failed",
        "Runledger migration operation and advisory-lock release both failed",
    )
    .with_sqlstate(sqlstate)
    .with_migration(migration)
}

fn online_index_execution_cause(
    error: &OnlineIndexExecutionError,
    remaining: usize,
) -> DiagnosticCause {
    let cause = schema_compatibility_cause(error.cause(), remaining);
    let primary = cause.with_migration(error.recorded_version().or(cause.migration));
    if matches!(
        error.cause(),
        SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(_)
            | SchemaCompatibilityError::OnlineIndexRollback(_)
    ) || (error.restoration_error().is_none()
        && matches!(error.cause(), SchemaCompatibilityError::OnlineIndex { .. }))
    {
        return primary;
    }
    let (sqlstate, migration) = match error.restoration_error() {
        Some(restoration) => prefer_primary_metadata(primary, sqlx_diagnostic_cause(restoration)),
        None => (primary.sqlstate, primary.migration),
    };
    let (code, summary) = if error.phase() == OnlineIndexPhase::Restore {
        (
            "runledger.online_index_restore_failed",
            "Runledger online index succeeded, but session restoration failed",
        )
    } else {
        (
            "runledger.online_index_execution_failed",
            "Runledger online index execution failed",
        )
    };
    DiagnosticCause::new(code, summary)
        .with_sqlstate(sqlstate)
        .with_migration(migration)
}

fn online_index_rollback_cause(
    error: &OnlineIndexRollbackError,
    remaining: usize,
) -> DiagnosticCause {
    let operation = schema_compatibility_cause(error.operation_error(), remaining);
    let rollback = sqlx_diagnostic_cause(error.rollback_error());
    let (sqlstate, migration) = prefer_primary_metadata(operation, rollback);
    DiagnosticCause::new(
        "runledger.online_index_rollback_failed",
        "Runledger online index repair and rollback both failed",
    )
    .with_sqlstate(sqlstate)
    .with_migration(migration)
}

impl RedactedDiagnostic for MigrationCleanupError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        migration_cleanup_cause(self, MAX_DIAGNOSTIC_DEPTH)
    }
}

impl RedactedDiagnostic for MigrationLockTimeout {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.migration_lock_timeout",
            "Runledger migration lock wait exceeded timeout",
        )
    }
}

impl RedactedDiagnostic for OnlineIndexExecutionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        online_index_execution_cause(self, MAX_DIAGNOSTIC_DEPTH)
    }
}

impl RedactedDiagnostic for OnlineIndexRollbackError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        online_index_rollback_cause(self, MAX_DIAGNOSTIC_DEPTH)
    }
}
