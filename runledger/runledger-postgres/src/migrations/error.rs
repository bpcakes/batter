use std::fmt;

use sqlx::migrate::MigrateError;

use super::{OnlineIndexProblem, WorkflowJobLinkTriggerDiagnostic};

mod cleanup;
mod online;
mod rollback;
pub use cleanup::MigrationCleanupError;
pub use online::{
    MigrationLockTimeout, MigrationTimeoutSetting, OnlineIndexExecutionError, OnlineIndexPhase,
};
pub use rollback::OnlineIndexRollbackError;

#[derive(Debug)]
#[non_exhaustive]
pub enum SchemaCompatibilityError {
    Query(sqlx::Error),
    Snapshot(Box<batter_sqlx::PgSnapshotError<SchemaCompatibilityError>>),
    MissingMigrationHistory {
        required_first_migration_version: i64,
    },
    LegacyIdempotencySnapshotsMissing {
        job_count: i64,
        workflow_count: i64,
    },
    WorkflowJobLinkExpandInvalid {
        compatibility_trigger_count: i64,
        inconsistent_link_count: i64,
    },
    WorkflowJobLinkExpandTriggersInvalid {
        trigger_diagnostics: Vec<WorkflowJobLinkTriggerDiagnostic>,
        inconsistent_link_count: i64,
    },
    Incompatible(MigrateError),
    MigrationUnlock(MigrateError),
    MigrationCleanup(MigrationCleanupError),
    MigrationLockTimeout(MigrationLockTimeout),
    OnlineIndexExecution(OnlineIndexExecutionError),
    /// Guarded INVALID-index removal and its rollback both failed.
    ///
    /// Removal runs inside an online build, so this is never returned at top
    /// level: it is only the [`OnlineIndexExecutionError::cause`] of
    /// [`Self::OnlineIndexExecution`], which itself can be the
    /// [`MigrationCleanupError::operation_error`] of [`Self::MigrationCleanup`].
    ///
    /// ```rust,no_run
    /// use runledger_postgres::SchemaCompatibilityError;
    /// # fn inspect(error: &SchemaCompatibilityError) {
    /// if let SchemaCompatibilityError::OnlineIndexExecution(execution) = error
    ///     && let SchemaCompatibilityError::OnlineIndexRollback(pair) = execution.cause()
    /// {
    ///     let (refusal, rollback) = (pair.operation_error(), pair.rollback_error());
    /// }
    /// # }
    /// ```
    OnlineIndexRollback(OnlineIndexRollbackError),
    /// Commit of guarded INVALID-index removal was not acknowledged. The
    /// removal may have committed; inspect the retained native cause explicitly.
    ///
    /// Like [`Self::OnlineIndexRollback`], this is only reachable through
    /// [`OnlineIndexExecutionError::cause`], never as the top-level error.
    ///
    /// ```rust,no_run
    /// use runledger_postgres::SchemaCompatibilityError;
    /// # fn inspect(error: &SchemaCompatibilityError) {
    /// if let SchemaCompatibilityError::OnlineIndexExecution(execution) = error
    ///     && let SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(commit) =
    ///         execution.cause()
    /// {
    ///     let native = commit.sqlx_error();
    ///     // No subsequent build ran, but removal may have committed.
    /// }
    /// # }
    /// ```
    OnlineIndexRepairCommitUnconfirmed(crate::CommitUnconfirmed),
    OnlineIndex {
        index: &'static str,
        problem: OnlineIndexProblem,
    },
}

impl fmt::Display for SchemaCompatibilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MigrationCleanup(error) => fmt::Display::fmt(error, f),
            Self::MigrationLockTimeout(error) => fmt::Display::fmt(error, f),
            Self::OnlineIndexExecution(error) => fmt::Display::fmt(error, f),
            Self::OnlineIndexRollback(error) => fmt::Display::fmt(error, f),
            Self::OnlineIndexRepairCommitUnconfirmed(error) => fmt::Display::fmt(error, f),
            Self::Snapshot(_) => f.write_str("Runledger schema snapshot failed"),
            Self::Query(error) => write!(
                f,
                "Runledger schema compatibility check could not query PostgreSQL state: {error}"
            ),
            Self::MissingMigrationHistory {
                required_first_migration_version,
            } => write!(
                f,
                "Runledger schema compatibility check requires the _sqlx_migrations table; apply or record Runledger migrations first (expected migration history starting at version {required_first_migration_version})"
            ),
            Self::LegacyIdempotencySnapshotsMissing {
                job_count,
                workflow_count,
            } => write!(
                f,
                "Runledger idempotency cutover requires enqueue_request snapshots for all keyed rows; found {job_count} legacy job rows and {workflow_count} legacy workflow rows"
            ),
            Self::WorkflowJobLinkExpandInvalid {
                compatibility_trigger_count,
                inconsistent_link_count,
            } => write!(
                f,
                "Runledger workflow-step/job expand schema requires all three expand-window triggers and empty reciprocal anti-joins before the contract migration; found {compatibility_trigger_count} valid triggers and {inconsistent_link_count} inconsistent relationships"
            ),
            Self::WorkflowJobLinkExpandTriggersInvalid {
                trigger_diagnostics,
                inconsistent_link_count,
            } => {
                f.write_str(
                    "Runledger workflow-step/job expand schema has invalid expand-window triggers: ",
                )?;
                for (index, diagnostic) in trigger_diagnostics.iter().enumerate() {
                    if index != 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{diagnostic}")?;
                }
                write!(
                    f,
                    "; found {inconsistent_link_count} inconsistent relationships"
                )
            }
            Self::OnlineIndex { index, problem } => {
                write!(f, "Runledger online index {index} {problem}")
            }
            Self::Incompatible(error) => write!(f, "{error}"),
            Self::MigrationUnlock(error) => {
                write!(
                    f,
                    "Runledger schema migration lock could not be released: {error}"
                )
            }
        }
    }
}

impl std::error::Error for SchemaCompatibilityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MigrationCleanup(error) => Some(error),
            Self::MigrationLockTimeout(error) => Some(error),
            Self::OnlineIndexExecution(error) => Some(error),
            Self::OnlineIndexRollback(error) => Some(error),
            Self::OnlineIndexRepairCommitUnconfirmed(error) => Some(error),
            Self::Query(error) => Some(error),
            Self::Snapshot(error) => Some(error),
            Self::MissingMigrationHistory { .. } | Self::OnlineIndex { .. } => None,
            Self::LegacyIdempotencySnapshotsMissing { .. } => None,
            Self::WorkflowJobLinkExpandInvalid { .. }
            | Self::WorkflowJobLinkExpandTriggersInvalid { .. } => None,
            Self::Incompatible(error) | Self::MigrationUnlock(error) => Some(error),
        }
    }
}

impl From<MigrateError> for SchemaCompatibilityError {
    fn from(error: MigrateError) -> Self {
        Self::Incompatible(error)
    }
}

impl From<sqlx::Error> for SchemaCompatibilityError {
    fn from(error: sqlx::Error) -> Self {
        Self::Query(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::tests::{assert_redacted, db_error};
    use batter_core::{RedactedDiagnostic, SqlState};

    #[test]
    fn migration_cleanup_keeps_operation_and_unlock_metadata_separate() {
        let mixed = MigrationCleanupError::new(
            SchemaCompatibilityError::Incompatible(MigrateError::VersionMismatch(202609050001)),
            MigrateError::Execute(db_error(Some("55P03"))),
        );
        let cause = mixed.diagnostic_cause();
        assert_eq!(cause.code, "runledger.migration_cleanup_failed");
        assert_eq!(cause.migration, Some(202609050001));
        assert_eq!(cause.sqlstate, None);
        assert_redacted(cause);

        let fallback = MigrationCleanupError::new(
            SchemaCompatibilityError::LegacyIdempotencySnapshotsMissing {
                job_count: 1,
                workflow_count: 0,
            },
            MigrateError::Execute(db_error(Some("55P03"))),
        );
        let fallback_cause = fallback.diagnostic_cause();
        assert_eq!(fallback_cause.code, "runledger.migration_cleanup_failed");
        assert_eq!(fallback_cause.sqlstate, SqlState::parse("55P03"));
        assert_eq!(fallback_cause.migration, None);
        assert_redacted(fallback_cause);
    }

    #[test]
    fn online_index_execution_and_rollback_keep_metadata_atomic() {
        let execution = OnlineIndexExecutionError::new(
            "idx_job_queue_scope_created_id",
            Some(202609050001),
            OnlineIndexPhase::Build,
            SchemaCompatibilityError::LegacyIdempotencySnapshotsMissing {
                job_count: 1,
                workflow_count: 0,
            },
            Some(db_error(Some("55P03"))),
        );
        let exec_cause = execution.diagnostic_cause();
        assert_eq!(exec_cause.code, "runledger.online_index_execution_failed");
        assert_eq!(exec_cause.migration, Some(202609050001));
        assert_eq!(exec_cause.sqlstate, None);
        assert_redacted(exec_cause);

        let rollback = OnlineIndexRollbackError::new(
            SchemaCompatibilityError::MissingMigrationHistory {
                required_first_migration_version: 202609050001,
            },
            db_error(Some("55P03")),
        );
        let rb_cause = rollback.diagnostic_cause();
        assert_eq!(rb_cause.code, "runledger.online_index_rollback_failed");
        assert_eq!(rb_cause.migration, Some(202609050001));
        assert_eq!(rb_cause.sqlstate, None);
        assert_redacted(rb_cause);
    }

    #[test]
    fn online_index_execution_preserves_unconfirmed_repair_commit_and_rollback() {
        let transport_unconfirmed =
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Build,
                SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(
                    crate::CommitUnconfirmed::new("drop_invalid_index", sqlx::Error::PoolClosed),
                ),
                Some(db_error(Some("55P03"))),
            ));
        let cause = transport_unconfirmed.diagnostic_cause();
        assert_eq!(cause.code, crate::CommitUnconfirmed::CODE);
        assert_eq!(cause.sqlstate, None);
        assert_eq!(cause.migration, Some(202609050001));
        assert_redacted(cause);

        let sqlstate_unconfirmed =
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Build,
                SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(
                    crate::CommitUnconfirmed::new("drop_invalid_index", db_error(Some("40001"))),
                ),
                None,
            ));
        let sqlstate_cause = sqlstate_unconfirmed.diagnostic_cause();
        assert_eq!(sqlstate_cause.code, crate::CommitUnconfirmed::CODE);
        assert_eq!(sqlstate_cause.sqlstate, SqlState::parse("40001"));
        assert_eq!(sqlstate_cause.migration, Some(202609050001));
        assert_redacted(sqlstate_cause);

        let nested_rollback =
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Build,
                SchemaCompatibilityError::OnlineIndexRollback(OnlineIndexRollbackError::new(
                    SchemaCompatibilityError::LegacyIdempotencySnapshotsMissing {
                        job_count: 1,
                        workflow_count: 0,
                    },
                    db_error(Some("08006")),
                )),
                None,
            ));
        let rb_cause = nested_rollback.diagnostic_cause();
        assert_eq!(rb_cause.code, "runledger.online_index_rollback_failed");
        assert_eq!(rb_cause.sqlstate, SqlState::parse("08006"));
        assert_eq!(rb_cause.migration, Some(202609050001));
        assert_redacted(rb_cause);
    }

    #[test]
    fn migration_cleanup_preserves_commit_unconfirmed_and_execution_preserves_index_problem() {
        let cleanup_unconfirmed = MigrationCleanupError::new(
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Build,
                SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(
                    crate::CommitUnconfirmed::new("drop_invalid_index", sqlx::Error::PoolClosed),
                ),
                None,
            )),
            MigrateError::Execute(db_error(Some("55P03"))),
        );
        let cleanup_cause = cleanup_unconfirmed.diagnostic_cause();
        assert_eq!(cleanup_cause.code, crate::CommitUnconfirmed::CODE);
        assert_eq!(cleanup_cause.sqlstate, None);
        assert_eq!(cleanup_cause.migration, Some(202609050001));
        assert_redacted(cleanup_cause);

        let changed =
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Build,
                SchemaCompatibilityError::OnlineIndex {
                    index: "idx_job_queue_scope_created_id",
                    problem: OnlineIndexProblem::ChangedDuringRepair,
                },
                None,
            ));
        let changed_cause = changed.diagnostic_cause();
        assert_eq!(
            changed_cause.code,
            "runledger.online_index_changed_during_repair"
        );
        assert_eq!(changed_cause.migration, Some(202609050001));

        let changed_with_restore =
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Build,
                SchemaCompatibilityError::OnlineIndex {
                    index: "idx_job_queue_scope_created_id",
                    problem: OnlineIndexProblem::ChangedDuringRepair,
                },
                Some(db_error(Some("55P03"))),
            ));
        let restore_cause = changed_with_restore.diagnostic_cause();
        assert_eq!(
            restore_cause.code,
            "runledger.online_index_execution_failed"
        );
        assert_eq!(restore_cause.migration, Some(202609050001));
        assert_eq!(restore_cause.sqlstate, None);
    }

    #[test]
    fn online_index_restore_phase_is_distinct_from_build_failure() {
        let build = SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
            "idx_job_queue_scope_created_id",
            Some(202609050001),
            OnlineIndexPhase::Build,
            SchemaCompatibilityError::Query(db_error(Some("55P03"))),
            None,
        ));
        let restore =
            SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
                "idx_job_queue_scope_created_id",
                Some(202609050001),
                OnlineIndexPhase::Restore,
                SchemaCompatibilityError::Query(db_error(Some("55P03"))),
                None,
            ));
        let build_cause = build.diagnostic_cause();
        let restore_cause = restore.diagnostic_cause();
        assert_eq!(build_cause.code, "runledger.online_index_execution_failed");
        assert_eq!(restore_cause.code, "runledger.online_index_restore_failed");
        assert_ne!(build_cause.code, restore_cause.code);
        assert_eq!(restore_cause.sqlstate, SqlState::parse("55P03"));
        assert_eq!(restore_cause.migration, Some(202609050001));
        assert_redacted(build_cause);
        assert_redacted(restore_cause);
    }
}
