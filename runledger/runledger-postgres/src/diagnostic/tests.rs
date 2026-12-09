mod report_records;

use crate::{
    CommitUnconfirmed, Error, OnlineIndexProblem, QueryError, RequiredIntentError, RollbackFailure,
    SchemaCompatibilityError,
    grants::RunledgerGrantError,
    jobs::{
        JobDefinitionCatalogSyncError, JobScheduleJobTypeReference, RequeueableJobStatus,
        WorkflowRunHandleError,
    },
};
use batter_core::{DiagnosticCause, RedactedDiagnostic, SqlState};
use batter_sqlx::PgSnapshotError;
use runledger_core::jobs::{JobStatus, JobTypeName};
use sqlx::{error::DatabaseError, migrate::MigrateError};
use std::{borrow::Cow, error::Error as StdError, fmt};

const SECRET: &str = "runledger-secret-7a1c";

#[derive(Debug)]
struct FakeDbError {
    code: Option<String>,
    message: String,
}

impl FakeDbError {
    fn new(code: Option<&str>) -> Self {
        Self {
            code: code.map(ToOwned::to_owned),
            message: format!("ERROR: secret detail {SECRET}"),
        }
    }
}

impl fmt::Display for FakeDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for FakeDbError {}

impl DatabaseError for FakeDbError {
    fn message(&self) -> &str {
        &self.message
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        self.code.as_deref().map(Cow::Borrowed)
    }

    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

pub(crate) fn db_error(code: Option<&str>) -> sqlx::Error {
    sqlx::Error::Database(Box::new(FakeDbError::new(code)))
}

pub(crate) fn assert_redacted(cause: DiagnosticCause) {
    let rendered = format!("{cause} {cause:?}");
    assert!(
        !rendered.contains(SECRET),
        "secret leaked into diagnostic cause: {rendered}"
    );
}

#[test]
fn schema_compatibility_error_extracts_sqlstate_migration_and_redacts_secrets() {
    let query_err = SchemaCompatibilityError::Query(db_error(Some("42501")));
    let query_cause = query_err.diagnostic_cause();
    assert_eq!(query_cause.code, "sqlx.database_error");
    assert_eq!(query_cause.sqlstate, SqlState::parse("42501"));
    assert_eq!(query_cause.migration, None);
    assert_redacted(query_cause);

    let missing_history = SchemaCompatibilityError::MissingMigrationHistory {
        required_first_migration_version: 202601010001,
    };
    let history_cause = missing_history.diagnostic_cause();
    assert_eq!(
        history_cause.code,
        "runledger.schema_missing_migration_history"
    );
    assert_eq!(
        history_cause.summary,
        "Runledger migration history table is missing"
    );
    assert_eq!(history_cause.migration, Some(202601010001));

    let exec_mig = SchemaCompatibilityError::Incompatible(MigrateError::ExecuteMigration(
        db_error(Some("23505")),
        202609050001,
    ));
    let exec_cause = exec_mig.diagnostic_cause();
    assert_eq!(exec_cause.code, "sqlx.migration_failed");
    assert_eq!(exec_cause.sqlstate, SqlState::parse("23505"));
    assert_eq!(exec_cause.migration, Some(202609050001));
    assert_redacted(exec_cause);

    let too_new = SchemaCompatibilityError::Incompatible(MigrateError::VersionTooNew(
        202609050001,
        202608010001,
    ));
    let too_new_cause = too_new.diagnostic_cause();
    assert_eq!(too_new_cause.code, "sqlx.migration_version_too_new");
    assert_eq!(too_new_cause.migration, Some(202609050001));

    let unlock =
        SchemaCompatibilityError::MigrationUnlock(MigrateError::Execute(db_error(Some("55P03"))));
    let unlock_cause = unlock.diagnostic_cause();
    assert_eq!(unlock_cause.code, "runledger.migration_unlock_failed");
    assert_eq!(unlock_cause.sqlstate, SqlState::parse("55P03"));
    assert_redacted(unlock_cause);

    let snapshot = SchemaCompatibilityError::Snapshot(Box::new(PgSnapshotError::Inspection(
        SchemaCompatibilityError::LegacyIdempotencySnapshotsMissing {
            job_count: 5,
            workflow_count: 2,
        },
    )));
    assert_eq!(
        snapshot.diagnostic_cause().code,
        "runledger.schema_legacy_idempotency_snapshots_missing"
    );

    for (problem, code) in [
        (
            OnlineIndexProblem::Missing,
            "runledger.online_index_missing",
        ),
        (
            OnlineIndexProblem::Invalid,
            "runledger.online_index_invalid",
        ),
        (
            OnlineIndexProblem::DefinitionMismatch,
            "runledger.online_index_definition_mismatch",
        ),
        (
            OnlineIndexProblem::StatementNotEmbedded,
            "runledger.online_index_statement_not_embedded",
        ),
        (
            OnlineIndexProblem::BuildInProgress,
            "runledger.online_index_build_in_progress",
        ),
        (
            OnlineIndexProblem::ChangedDuringRepair,
            "runledger.online_index_changed_during_repair",
        ),
        (
            OnlineIndexProblem::ExternalCannotAdopt,
            "runledger.online_index_external_cannot_adopt",
        ),
    ] {
        let err = SchemaCompatibilityError::OnlineIndex {
            index: "idx_job_queue_scope_created_id",
            problem,
        };
        assert_eq!(err.diagnostic_cause().code, code);
    }

    let build_in_progress = SchemaCompatibilityError::OnlineIndex {
        index: "idx_job_queue_scope_created_id",
        problem: OnlineIndexProblem::BuildInProgress,
    };
    assert!(
        build_in_progress
            .diagnostic_cause()
            .summary
            .contains("may be in progress"),
        "BuildInProgress summary must not claim a build was directly observed"
    );
}

#[test]
fn postgres_error_query_commit_rollback_and_job_errors_redact_secrets() {
    for (err, code) in [
        (
            Error::ConfigError(format!("cfg {SECRET}")),
            "runledger.config_error",
        ),
        (
            Error::ConnectionError(format!("postgres://u:{SECRET}@host")),
            "runledger.connection_error",
        ),
        (
            Error::MigrationError(format!("mig {SECRET}")),
            "runledger.migration_error",
        ),
    ] {
        let cause = err.diagnostic_cause();
        assert_eq!(cause.code, code);
        assert_redacted(cause);
    }

    let query = QueryError::from_sqlx(db_error(Some("23505")), Some(SECRET));
    let query_cause = query.diagnostic_cause();
    assert_eq!(query_cause.code, "db.unique_violation");
    assert_eq!(query_cause.sqlstate, SqlState::parse("23505"));
    assert_redacted(query_cause);

    let bad_state = QueryError::from_sqlx(db_error(Some("not-a-sqlstate")), Some(SECRET));
    assert_eq!(bad_state.diagnostic_cause().sqlstate, None);
    assert_redacted(bad_state.diagnostic_cause());

    let commit = CommitUnconfirmed::new("commit_jobs", db_error(Some("40001")));
    let commit_cause = commit.diagnostic_cause();
    assert_eq!(commit_cause.code, CommitUnconfirmed::CODE);
    assert_eq!(commit_cause.sqlstate, SqlState::parse("40001"));
    assert_redacted(commit_cause);

    let invalid_commit = CommitUnconfirmed::new("commit_jobs", db_error(Some("invalid-state")));
    let invalid_commit_cause = invalid_commit.diagnostic_cause();
    assert_eq!(invalid_commit_cause.code, CommitUnconfirmed::CODE);
    assert_eq!(invalid_commit_cause.sqlstate, None);
    assert_redacted(invalid_commit_cause);

    let rollback = RollbackFailure {
        operation: Error::QueryError(query),
        rollback: sqlx::Error::PoolClosed,
    };
    let rb_cause = rollback.diagnostic_cause();
    assert_eq!(rb_cause.code, "runledger.rollback_failed");
    assert_eq!(rb_cause.sqlstate, SqlState::parse("23505"));
    assert_redacted(rb_cause);

    let required = RequiredIntentError::Storage(Error::ConnectionError(format!("url {SECRET}")));
    assert_eq!(
        required.diagnostic_cause().code,
        "runledger.connection_error"
    );
    assert_redacted(required.diagnostic_cause());

    assert_eq!(
        RunledgerGrantError::EmptySelection.diagnostic_cause().code,
        "runledger.grants_empty_selection"
    );

    let sync_err = JobDefinitionCatalogSyncError::ActiveScheduleForAbsentJobType(
        JobScheduleJobTypeReference {
            schedule_name: format!("sched_{SECRET}"),
            job_type: JobTypeName::new(format!("job_{SECRET}")).expect("valid job type"),
        },
    );
    assert_eq!(
        sync_err.diagnostic_cause().code,
        "runledger.catalog_sync_active_schedule_absent_job_type"
    );
    assert_redacted(sync_err.diagnostic_cause());

    let non_requeueable =
        RequeueableJobStatus::try_from(JobStatus::Pending).expect_err("pending not requeueable");
    assert_eq!(
        non_requeueable.diagnostic_cause().code,
        "runledger.job_status_not_requeueable"
    );
    assert_eq!(
        WorkflowRunHandleError::Timeout.diagnostic_cause().code,
        "runledger.workflow_timeout"
    );
}

#[test]
fn query_error_retains_migration_version_and_sqlstate() {
    let wrapped = QueryError::from_sqlx(
        sqlx::Error::Migrate(Box::new(MigrateError::ExecuteMigration(
            db_error(Some("23505")),
            202609050001,
        ))),
        Some(SECRET),
    );
    let cause = wrapped.diagnostic_cause();
    assert_eq!(cause.sqlstate, SqlState::parse("23505"));
    assert_eq!(cause.migration, Some(202609050001));
    assert_redacted(cause);
}

#[test]
fn rollback_failure_depth_is_bounded_and_metadata_stays_atomic() {
    let mut nested =
        Error::QueryError(QueryError::from_sqlx(db_error(Some("23505")), Some(SECRET)));
    for _ in 0..20 {
        nested = Error::RollbackFailure(Box::new(RollbackFailure {
            operation: nested,
            rollback: sqlx::Error::PoolClosed,
        }));
    }
    let deep_cause = nested.diagnostic_cause();
    assert_eq!(deep_cause.code, "runledger.rollback_failed");
    assert_eq!(deep_cause.sqlstate, None);
    assert_eq!(deep_cause.migration, None);
    assert_redacted(deep_cause);

    let primary_migration_only = RollbackFailure {
        operation: Error::QueryError(QueryError::from_sqlx(
            sqlx::Error::Migrate(Box::new(MigrateError::VersionMismatch(202609050001))),
            Some(SECRET),
        )),
        rollback: db_error(Some("55P03")),
    };
    let rb_cause = primary_migration_only.diagnostic_cause();
    assert_eq!(rb_cause.code, "runledger.rollback_failed");
    assert_eq!(rb_cause.migration, Some(202609050001));
    assert_eq!(rb_cause.sqlstate, None);
    assert_redacted(rb_cause);

    let fallback_to_rollback = RollbackFailure {
        operation: Error::ConnectionError(format!("postgres://user:{SECRET}@host")),
        rollback: db_error(Some("55P03")),
    };
    let fb_cause = fallback_to_rollback.diagnostic_cause();
    assert_eq!(fb_cause.code, "runledger.rollback_failed");
    assert_eq!(fb_cause.sqlstate, SqlState::parse("55P03"));
    assert_eq!(fb_cause.migration, None);
    assert_redacted(fb_cause);
}

#[test]
fn schema_snapshot_cleanup_keeps_independent_metadata_separate() {
    let cleanup = SchemaCompatibilityError::Snapshot(Box::new(PgSnapshotError::Cleanup {
        inspection: SchemaCompatibilityError::MissingMigrationHistory {
            required_first_migration_version: 202609050001,
        },
        cleanup: batter_sqlx::PgTransactionError::Query(batter_sqlx::SqlxFailure::from(db_error(
            Some("55P03"),
        ))),
    }));
    let cause = cleanup.diagnostic_cause();
    assert_eq!(cause.code, "sqlx.snapshot_cleanup_failed");
    assert_eq!(cause.sqlstate, SqlState::parse("55P03"));
    assert_eq!(cause.migration, None);
    assert_redacted(cause);
}

#[test]
fn schema_compatibility_nested_snapshots_enforce_depth_limit() {
    fn wrap_snapshots(depth: usize) -> SchemaCompatibilityError {
        let mut err = SchemaCompatibilityError::MissingMigrationHistory {
            required_first_migration_version: 202609050001,
        };
        for _ in 0..depth {
            err = SchemaCompatibilityError::Snapshot(Box::new(PgSnapshotError::Inspection(err)));
        }
        err
    }

    let accepted = wrap_snapshots(7).diagnostic_cause();
    assert_eq!(accepted.code, "runledger.schema_missing_migration_history");
    assert_eq!(accepted.migration, Some(202609050001));

    let truncated = wrap_snapshots(8).diagnostic_cause();
    assert_eq!(truncated.code, "runledger.schema_incompatible");
    assert_eq!(truncated.sqlstate, None);
    assert_eq!(truncated.migration, None);
}
