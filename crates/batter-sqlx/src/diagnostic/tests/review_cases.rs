use super::{assert_redacted, db_error};
use crate::{
    PgAtomicError, PgDecisionError, PgScopeError, PgScopeFailure, PgSnapshotError,
    PgTransactionError, SqlxFailure, managed::ManagedApplyWithError,
    verification::VerificationError,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic, SqlState, operation::OperationError};
use sqlx::migrate::MigrateError;
use std::io;

fn extract_native_scope(error: &PgScopeError<sqlx::Error>) -> DiagnosticCause {
    error.diagnostic_cause()
}

#[test]
fn native_sqlx_scope_atomic_snapshot_and_managed_wrappers_extract_causes() {
    let scope_app = PgScopeError::Application(db_error(Some("23505")));
    let scope_app_cause = extract_native_scope(&scope_app);
    assert_eq!(
        scope_app_cause.code, "sqlx.database_error",
        "native scope application code"
    );
    assert_eq!(
        scope_app_cause.sqlstate,
        SqlState::parse("23505"),
        "native scope application sqlstate"
    );
    assert_redacted(scope_app_cause);

    let scope_term: PgScopeError<sqlx::Error> =
        PgScopeError::Terminal(PgScopeFailure::OperationAbandoned);
    assert_eq!(
        scope_term.diagnostic_cause().code,
        "sqlx.scope_abandoned",
        "native scope terminal code"
    );

    let atomic_sqlx: PgAtomicError<i64, sqlx::Error> =
        PgAtomicError::Rejected(db_error(Some("40001")));
    let atomic_sqlx_cause = atomic_sqlx.diagnostic_cause();
    assert_eq!(
        atomic_sqlx_cause.sqlstate,
        SqlState::parse("40001"),
        "native atomic sqlx sqlstate"
    );
    assert_redacted(atomic_sqlx_cause);

    let atomic_scope: PgAtomicError<i64, PgScopeError<sqlx::Error>> =
        PgAtomicError::Rejected(PgScopeError::Application(db_error(Some("23503"))));
    let atomic_scope_cause = atomic_scope.diagnostic_cause();
    assert_eq!(
        atomic_scope_cause.sqlstate,
        SqlState::parse("23503"),
        "native atomic scope sqlstate"
    );
    assert_redacted(atomic_scope_cause);

    let op_atomic: OperationError<PgAtomicError<i64, PgScopeError<sqlx::Error>>> =
        OperationError::Failed(PgAtomicError::Rejected(PgScopeError::Terminal(
            PgScopeFailure::OperationAbandoned,
        )));
    assert_eq!(
        op_atomic
            .diagnostic_cause_with(|err| err.diagnostic_cause())
            .code,
        "sqlx.scope_abandoned",
        "operation wrapper delegates to native atomic scope"
    );

    let snapshot = PgSnapshotError::Inspection(db_error(Some("42501")));
    assert_eq!(
        snapshot.diagnostic_cause().sqlstate,
        SqlState::parse("42501"),
        "native snapshot inspection sqlstate"
    );
    assert_redacted(snapshot.diagnostic_cause());

    let managed = ManagedApplyWithError::Application(db_error(Some("22012")));
    assert_eq!(
        managed.diagnostic_cause().sqlstate,
        SqlState::parse("22012"),
        "native managed apply callback sqlstate"
    );
    assert_redacted(managed.diagnostic_cause());
}

#[test]
fn snapshot_cleanup_does_not_mix_metadata_across_independent_failures() {
    let cleanup_has_sqlstate_only: PgSnapshotError<SqlxFailure> = PgSnapshotError::Cleanup {
        inspection: SqlxFailure::from(sqlx::Error::Migrate(Box::new(
            MigrateError::VersionMismatch(202609090001),
        ))),
        cleanup: PgTransactionError::Query(SqlxFailure::from(db_error(Some("55P03")))),
    };
    let cause = cleanup_has_sqlstate_only.diagnostic_cause();
    assert_eq!(
        cause.code, "sqlx.snapshot_cleanup_failed",
        "snapshot cleanup code"
    );
    assert_eq!(
        cause.sqlstate,
        SqlState::parse("55P03"),
        "cleanup sqlstate preserved"
    );
    assert_eq!(
        cause.migration, None,
        "inspection migration must not be mixed with cleanup sqlstate"
    );
    assert_redacted(cause);

    let fallback_to_inspection: PgSnapshotError<SqlxFailure> = PgSnapshotError::Cleanup {
        inspection: SqlxFailure::from(sqlx::Error::Migrate(Box::new(
            MigrateError::VersionMismatch(202609090001),
        ))),
        cleanup: PgTransactionError::TransactionBoundaryLost,
    };
    let fallback_cause = fallback_to_inspection.diagnostic_cause();
    assert_eq!(
        fallback_cause.code, "sqlx.snapshot_cleanup_failed",
        "snapshot cleanup fallback code"
    );
    assert_eq!(fallback_cause.sqlstate, None, "no fallback sqlstate");
    assert_eq!(
        fallback_cause.migration,
        Some(202609090001),
        "falls back to inspection metadata unit when cleanup has neither"
    );
}

#[test]
fn verification_rollback_traversal_is_depth_bounded() {
    let mut err = VerificationError::Native(SqlxFailure::from(db_error(Some("42501"))));
    for _ in 0..20 {
        err = VerificationError::Rollback {
            primary: Some(Box::new(err)),
            source: SqlxFailure::from(sqlx::Error::PoolClosed),
        };
    }
    let cause = err.diagnostic_cause();
    assert_eq!(
        cause.code, "sqlx.verification_rollback_failed",
        "deep rollback chain falls back at depth limit"
    );
    assert_eq!(cause.sqlstate, None, "depth cap drops deeply nested state");
    assert_eq!(
        cause.migration, None,
        "depth cap drops deeply nested migration"
    );
    assert_redacted(cause);
}

#[test]
fn decision_read_preserves_dispatch_stage_for_identical_sqlx_error() {
    use super::SECRET;

    let args_encode = PgDecisionError::Arguments(SqlxFailure::from(sqlx::Error::Encode(Box::new(
        io::Error::other(format!("encode {SECRET}")),
    ))));
    let stmt_encode = PgDecisionError::Statement(SqlxFailure::from(sqlx::Error::Encode(Box::new(
        io::Error::other(format!("encode {SECRET}")),
    ))));
    let acq_db = PgDecisionError::Acquisition(SqlxFailure::from(db_error(Some("28P01"))));
    let stmt_db = PgDecisionError::Statement(SqlxFailure::from(db_error(Some("42601"))));

    let args_cause = args_encode.diagnostic_cause();
    let stmt_encode_cause = stmt_encode.diagnostic_cause();
    let acq_cause = acq_db.diagnostic_cause();
    let stmt_db_cause = stmt_db.diagnostic_cause();

    assert_eq!(
        args_cause.code, "sqlx.decision_arguments_failed",
        "arguments encode keeps pre-send stage"
    );
    assert_eq!(
        stmt_encode_cause.code, "sqlx.decision_statement_failed",
        "statement encode keeps unknown-outcome stage"
    );
    assert_ne!(
        args_cause.code, stmt_encode_cause.code,
        "identical inner SQLx errors must remain distinguishable across dispatch"
    );
    assert_eq!(
        acq_cause.code, "sqlx.decision_acquisition_failed",
        "acquisition keeps pre-send stage"
    );
    assert_eq!(
        acq_cause.sqlstate,
        SqlState::parse("28P01"),
        "acquisition retains validated sqlstate"
    );
    assert_eq!(
        stmt_db_cause.code, "sqlx.decision_statement_failed",
        "statement db error keeps statement stage"
    );
    assert_eq!(
        stmt_db_cause.sqlstate,
        SqlState::parse("42601"),
        "statement retains validated sqlstate"
    );
    assert_redacted(args_cause);
    assert_redacted(stmt_encode_cause);
    assert_redacted(acq_cause);
    assert_redacted(stmt_db_cause);
}

#[test]
fn verification_rollback_retains_rollback_metadata_when_primary_has_none() {
    let capacity_then_rollback = VerificationError::Rollback {
        primary: Some(Box::new(VerificationError::CatalogCapacity)),
        source: SqlxFailure::from(db_error(Some("08006"))),
    };
    let cause = capacity_then_rollback.diagnostic_cause();
    assert_eq!(
        cause.code, "sqlx.verification_rollback_failed",
        "non-SQL primary plus SQL rollback reports rollback failure rather than dropping rollback"
    );
    assert_eq!(
        cause.sqlstate,
        SqlState::parse("08006"),
        "retains rollback sqlstate on rollback code"
    );
    assert_redacted(cause);

    let sql_primary_then_rollback = VerificationError::Rollback {
        primary: Some(Box::new(VerificationError::Native(SqlxFailure::from(
            db_error(Some("42501")),
        )))),
        source: SqlxFailure::from(db_error(Some("08006"))),
    };
    let primary_cause = sql_primary_then_rollback.diagnostic_cause();
    assert_eq!(
        primary_cause.code, "sqlx.database_error",
        "primary with metadata stays primary"
    );
    assert_eq!(
        primary_cause.sqlstate,
        SqlState::parse("42501"),
        "retains primary sqlstate without mixing rollback state"
    );
    assert_redacted(primary_cause);
}

#[test]
fn verification_rollback_retains_intermediate_savepoint_metadata() {
    let savepoint_only_state = VerificationError::Rollback {
        primary: Some(Box::new(VerificationError::Rollback {
            primary: Some(Box::new(VerificationError::CatalogCapacity)),
            source: SqlxFailure::from(db_error(Some("55P03"))),
        })),
        source: SqlxFailure::from(sqlx::Error::PoolClosed),
    };
    let cause = savepoint_only_state.diagnostic_cause();
    assert_eq!(
        cause.code, "sqlx.verification_rollback_failed",
        "two-level rollback reports rollback failure"
    );
    assert_eq!(
        cause.sqlstate,
        SqlState::parse("55P03"),
        "retains intermediate savepoint rollback sqlstate when outer and primary have none"
    );
    assert_redacted(cause);

    let outer_wins = VerificationError::Rollback {
        primary: Some(Box::new(VerificationError::Rollback {
            primary: Some(Box::new(VerificationError::CatalogCapacity)),
            source: SqlxFailure::from(db_error(Some("55P03"))),
        })),
        source: SqlxFailure::from(db_error(Some("08006"))),
    };
    assert_eq!(
        outer_wins.diagnostic_cause().sqlstate,
        SqlState::parse("08006"),
        "nearest rollback metadata takes precedence"
    );
}

#[test]
fn managed_apply_unconfirmed_falls_back_to_application_metadata() {
    let app_fallback: ManagedApplyWithError<sqlx::Error> = ManagedApplyWithError::Unconfirmed {
        error: PgTransactionError::TransactionBoundaryLost,
        application: Some(db_error(Some("23505"))),
    };
    let cause = app_fallback.diagnostic_cause();
    assert_eq!(
        cause.code, "sqlx.managed_apply_unconfirmed",
        "preserves unconfirmed code"
    );
    assert_eq!(
        cause.sqlstate,
        SqlState::parse("23505"),
        "falls back to application sqlstate when recovery carries none"
    );
    assert_redacted(cause);

    let recovery_atomic: ManagedApplyWithError<sqlx::Error> = ManagedApplyWithError::Unconfirmed {
        error: PgTransactionError::Query(SqlxFailure::from(db_error(Some("08006")))),
        application: Some(sqlx::Error::Migrate(Box::new(
            MigrateError::VersionMismatch(202609090001),
        ))),
    };
    let recovery_cause = recovery_atomic.diagnostic_cause();
    assert_eq!(
        recovery_cause.code, "sqlx.managed_apply_unconfirmed",
        "preserves unconfirmed code"
    );
    assert_eq!(
        recovery_cause.sqlstate,
        SqlState::parse("08006"),
        "keeps recovery sqlstate"
    );
    assert_eq!(
        recovery_cause.migration, None,
        "does not mix application migration with recovery sqlstate"
    );
}

#[cfg(feature = "test-support")]
#[test]
fn fixture_connect_distinguishes_cleanup_failure() {
    use super::SECRET;
    use crate::test_support::FixtureError;

    let both_failed = FixtureError::Connect {
        source: db_error(Some("08006")),
        cleanup: Some(postgres_test_harness::Error::InvalidConfiguration { reason: SECRET }),
    };
    let both_cause = both_failed.diagnostic_cause();
    assert_eq!(
        both_cause.code, "sqlx.fixture_connect_and_cleanup_failed",
        "connect + cleanup failure gets distinct code"
    );
    assert_eq!(
        both_cause.sqlstate,
        SqlState::parse("08006"),
        "retains validated connection sqlstate"
    );
    assert_redacted(both_cause);

    let timeout_with_cleanup = FixtureError::Connect {
        source: sqlx::Error::PoolTimedOut,
        cleanup: Some(postgres_test_harness::Error::InvalidConfiguration { reason: SECRET }),
    };
    let timeout_cleanup_cause = timeout_with_cleanup.diagnostic_cause();
    assert_eq!(
        timeout_cleanup_cause.code, "sqlx.fixture_connect_and_cleanup_failed",
        "pool timeout + cleanup failure stays distinct from pool timeout alone"
    );
    assert_eq!(timeout_cleanup_cause.sqlstate, None, "no sqlstate");
    assert_redacted(timeout_cleanup_cause);

    let connect_only = FixtureError::Connect {
        source: sqlx::Error::PoolTimedOut,
        cleanup: None,
    };
    assert_eq!(
        connect_only.diagnostic_cause().code,
        "sqlx.pool_timed_out",
        "connect failure with clean teardown delegates to sqlx cause"
    );
}
