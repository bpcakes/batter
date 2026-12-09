use super::{assert_redacted, db_error};
use crate::{
    PgAtomicError, PgAtomicUncertainty, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgTransactionError, SqlxFailure, verification::VerificationError,
};
use batter_core::{RedactedDiagnostic, SqlState};
use sqlx::migrate::MigrateError;
use std::sync::Arc;

fn wrap_rollbacks_with_inner_source(total_rollbacks: usize, code: &str) -> VerificationError {
    let mut err = VerificationError::Rollback {
        primary: Some(Box::new(VerificationError::CatalogCapacity)),
        source: SqlxFailure::from(db_error(Some(code))),
    };
    for _ in 1..total_rollbacks {
        err = VerificationError::Rollback {
            primary: Some(Box::new(err)),
            source: SqlxFailure::from(sqlx::Error::PoolClosed),
        };
    }
    err
}

#[test]
fn verification_rollback_depth_boundary_checks_budget_before_source() {
    let accepted = wrap_rollbacks_with_inner_source(8, "55P03").diagnostic_cause();
    assert_eq!(
        accepted.code, "sqlx.verification_rollback_failed",
        "8th rollback stays within depth budget"
    );
    assert_eq!(
        accepted.sqlstate,
        SqlState::parse("55P03"),
        "8th rollback source sqlstate is accepted"
    );
    assert_redacted(accepted);

    let truncated = wrap_rollbacks_with_inner_source(9, "55P03").diagnostic_cause();
    assert_eq!(
        truncated.code, "sqlx.verification_rollback_failed",
        "9th rollback truncates at depth budget"
    );
    assert_eq!(
        truncated.sqlstate, None,
        "9th rollback source sqlstate must not escape depth budget"
    );

    let mut nine_with_none_leaf = VerificationError::Rollback {
        primary: None,
        source: SqlxFailure::from(db_error(Some("55P03"))),
    };
    for _ in 0..8 {
        nine_with_none_leaf = VerificationError::Rollback {
            primary: Some(Box::new(nine_with_none_leaf)),
            source: SqlxFailure::from(sqlx::Error::PoolClosed),
        };
    }
    let truncated_none = nine_with_none_leaf.diagnostic_cause();
    assert_eq!(
        truncated_none.code, "sqlx.verification_rollback_failed",
        "9th primary-None rollback truncates at depth budget"
    );
    assert_eq!(
        truncated_none.sqlstate, None,
        "9th primary-None rollback source sqlstate must not escape depth budget"
    );
}

#[test]
fn scope_recovery_and_atomic_uncertainty_fall_back_to_application_metadata() {
    let scope_fallback: PgScopeError<sqlx::Error> =
        PgScopeError::Terminal(PgScopeFailure::Recovery {
            application: db_error(Some("23505")),
            recovery: Arc::new(PgTransactionError::TransactionBoundaryLost),
        });
    let scope_cause = scope_fallback.diagnostic_cause();
    assert_eq!(
        scope_cause.code, "sqlx.scope_recovery_failed",
        "preserves recovery failure code"
    );
    assert_eq!(
        scope_cause.sqlstate,
        SqlState::parse("23505"),
        "falls back to application sqlstate when recovery has none"
    );
    assert_redacted(scope_cause);

    let scope_atomic: PgScopeFailure<sqlx::Error> = PgScopeFailure::Recovery {
        application: sqlx::Error::Migrate(Box::new(MigrateError::VersionMismatch(202609090001))),
        recovery: Arc::new(PgTransactionError::Query(SqlxFailure::from(db_error(
            Some("57P01"),
        )))),
    };
    let scope_atomic_cause = scope_atomic.diagnostic_cause();
    assert_eq!(
        scope_atomic_cause.sqlstate,
        SqlState::parse("57P01"),
        "recovery sqlstate takes precedence"
    );
    assert_eq!(
        scope_atomic_cause.migration, None,
        "does not mix application migration with recovery sqlstate"
    );

    let rollback_fallback: PgAtomicError<(), sqlx::Error> =
        PgAtomicError::Uncertain(PgAtomicUncertainty::RollbackUnconfirmed {
            rejection: db_error(Some("40001")),
            cause: PgTransactionError::TransactionBoundaryLost,
        });
    let rb_cause = rollback_fallback.diagnostic_cause();
    assert_eq!(
        rb_cause.code, "sqlx.rollback_unconfirmed",
        "preserves rollback_unconfirmed code"
    );
    assert_eq!(
        rb_cause.sqlstate,
        SqlState::parse("40001"),
        "falls back to rejection sqlstate when rollback cause has none"
    );
    assert_redacted(rb_cause);

    let rollback_atomic: PgAtomicUncertainty<(), sqlx::Error> =
        PgAtomicUncertainty::RollbackUnconfirmed {
            rejection: sqlx::Error::Migrate(Box::new(MigrateError::VersionMismatch(202609090001))),
            cause: PgTransactionError::Query(SqlxFailure::from(db_error(Some("08006")))),
        };
    let rb_atomic_cause = rollback_atomic.diagnostic_cause();
    assert_eq!(
        rb_atomic_cause.sqlstate,
        SqlState::parse("08006"),
        "rollback cause sqlstate takes precedence"
    );
    assert_eq!(
        rb_atomic_cause.migration, None,
        "does not mix rejection migration with rollback sqlstate"
    );

    let scope_lost_err: PgAtomicError<(), PgScopeError<sqlx::Error>> =
        PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Err(PgScopeError::Application(db_error(Some("23503")))),
            cause: PgScopeLoss::OperationAbandoned,
        });
    let lost_cause = scope_lost_err.diagnostic_cause();
    assert_eq!(
        lost_cause.code, "sqlx.scope_lost",
        "preserves scope_lost code"
    );
    assert_eq!(
        lost_cause.sqlstate,
        SqlState::parse("23503"),
        "falls back to retained Err sqlstate on ScopeLost"
    );
    assert_redacted(lost_cause);

    let scope_lost_ok: PgAtomicUncertainty<(), sqlx::Error> = PgAtomicUncertainty::ScopeLost {
        result: Ok(()),
        cause: PgScopeLoss::OperationAbandoned,
    };
    let lost_ok_cause =
        scope_lost_ok.diagnostic_cause_with(|_| panic!("Ok result must not invoke mapper"));
    assert_eq!(lost_ok_cause.code, "sqlx.scope_lost", "ScopeLost Ok code");
    assert_eq!(lost_ok_cause.sqlstate, None, "no sqlstate on ScopeLost Ok");
}
