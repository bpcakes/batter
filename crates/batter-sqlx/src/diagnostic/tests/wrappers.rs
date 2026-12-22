use super::{SECRET, assert_redacted, db_error};
use crate::{
    CommitUnconfirmed, PgAtomicError, PgAtomicUncertainty, PgDecisionError, PgDecisionStage,
    PgScopeError, PgScopeFailure, PgScopeLoss, PgSnapshotError, PgTransactionError, SqlxFailure,
    managed::{
        ManagedApplyError, ManagedApplyWithError, ManagedObjectError, ManagedReleaseError,
        ManagedRevision,
    },
    verification::{GrantRenderError, ManifestError, PlanError, PolicyError, VerificationError},
};
use batter_core::{
    RedactedDiagnostic, SqlState,
    operation::{Interruption, OperationError},
};
use std::{io, sync::Arc};

#[test]
fn transaction_atomic_decision_and_snapshot_errors_implement_redacted_diagnostic() {
    let tx_err = PgTransactionError::Query(SqlxFailure::from(db_error(Some("40001"))));
    assert_eq!(
        tx_err.diagnostic_cause().sqlstate,
        SqlState::parse("40001"),
        "tx sqlstate"
    );
    assert_redacted(tx_err.diagnostic_cause());

    let commit = CommitUnconfirmed(PgTransactionError::Query(SqlxFailure::from(db_error(
        Some("40001"),
    ))));
    let commit_cause = commit.diagnostic_cause();
    assert_eq!(commit_cause.code, "sqlx.commit_unconfirmed", "commit code");
    assert_eq!(
        commit_cause.sqlstate,
        SqlState::parse("40001"),
        "commit sqlstate"
    );

    let atomic: PgAtomicError<(), PgScopeError<SqlxFailure>> =
        PgAtomicError::Uncertain(PgAtomicUncertainty::RollbackUnconfirmed {
            rejection: PgScopeError::Application(SqlxFailure::from(sqlx::Error::RowNotFound)),
            cause: PgTransactionError::Query(SqlxFailure::from(db_error(Some("08006")))),
        });
    assert_eq!(
        atomic.diagnostic_cause().code,
        "sqlx.rollback_unconfirmed",
        "atomic code"
    );
    assert_eq!(
        atomic.diagnostic_cause().sqlstate,
        SqlState::parse("08006"),
        "atomic sqlstate"
    );

    let scope_failure: PgScopeFailure<io::Error> = PgScopeFailure::Recovery {
        application: io::Error::other(SECRET),
        recovery: Arc::new(PgTransactionError::Query(SqlxFailure::from(db_error(
            Some("57P01"),
        )))),
    };
    assert_eq!(
        scope_failure.diagnostic_cause().code,
        "sqlx.scope_recovery_failed",
        "scope recovery code"
    );
    assert_eq!(
        scope_failure.diagnostic_cause().sqlstate,
        SqlState::parse("57P01"),
        "scope recovery sqlstate"
    );
    assert_redacted(scope_failure.diagnostic_cause());
    assert_eq!(
        PgScopeLoss::OperationAbandoned.diagnostic_cause().code,
        "sqlx.scope_abandoned",
        "scope loss code"
    );

    let decision = PgDecisionError::Interrupted {
        reason: Interruption::DeadlineExceeded,
        stage: PgDecisionStage::Statement,
    };
    assert_eq!(
        decision.diagnostic_cause().code,
        "sqlx.decision_deadline_in_flight",
        "decision in-flight deadline"
    );

    let snapshot: PgSnapshotError<SqlxFailure> = PgSnapshotError::Cleanup {
        inspection: SqlxFailure::from(db_error(Some("42501"))),
        cleanup: PgTransactionError::TransactionBoundaryLost,
    };
    let snap_cause = snapshot.diagnostic_cause();
    assert_eq!(
        snap_cause.code, "sqlx.snapshot_cleanup_failed",
        "snapshot cleanup code"
    );
    assert_eq!(
        snap_cause.sqlstate,
        SqlState::parse("42501"),
        "preserved inspection sqlstate"
    );
}

#[test]
fn managed_and_verification_errors_implement_redacted_diagnostic() {
    let obj = ManagedObjectError::DuplicateObject {
        identity: format!("secret_schema.{SECRET}"),
    };
    assert_eq!(
        obj.diagnostic_cause().code,
        "sqlx.managed_object_duplicate",
        "managed obj code"
    );
    assert_redacted(obj.diagnostic_cause());

    let rev = ManagedRevision::new(1).expect("valid revision");
    assert_eq!(
        ManagedReleaseError::RevisionConflict { revision: rev }
            .diagnostic_cause()
            .code,
        "sqlx.managed_release_revision_conflict",
        "release conflict"
    );

    let apply_with: ManagedApplyWithError<SqlxFailure> =
        ManagedApplyWithError::Apply(ManagedApplyError::IdentityMismatch {
            identity: format!("obj_{SECRET}"),
        });
    assert_eq!(
        apply_with.diagnostic_cause().code,
        "sqlx.managed_apply_identity_mismatch",
        "apply mismatch"
    );
    assert_redacted(apply_with.diagnostic_cause());

    let abandoned = ManagedApplyError::AbandonedObjects {
        identities: vec![format!("obj_{SECRET}")],
    };
    assert_eq!(
        abandoned.diagnostic_cause().code,
        "sqlx.managed_apply_abandoned_objects",
        "abandoned objects"
    );
    assert_redacted(abandoned.diagnostic_cause());

    assert_eq!(
        PolicyError::InvalidIdentifier.diagnostic_cause().code,
        "sqlx.verification_policy_invalid_identifier",
        "policy error"
    );
    assert_eq!(
        PolicyError::AuthorityInputs {
            limit: 20_000,
            count: 20_001,
        }
        .diagnostic_cause()
        .code,
        "sqlx.verification_policy_authority_inputs",
        "authority input error"
    );
    assert_eq!(
        PlanError::ConflictingLedger.diagnostic_cause().code,
        "sqlx.verification_plan_conflicting_ledger",
        "plan error"
    );
    assert_eq!(
        ManifestError::EmptyTarget.diagnostic_cause().code,
        "sqlx.verification_manifest_empty_target",
        "manifest error"
    );
    assert_eq!(
        GrantRenderError::InvalidRoleTarget.diagnostic_cause().code,
        "sqlx.grant_render_invalid_role_target",
        "grant render error"
    );

    let verify_rollback = VerificationError::Rollback {
        primary: Some(Box::new(VerificationError::Native(SqlxFailure::from(
            db_error(Some("42501")),
        )))),
        source: SqlxFailure::from(sqlx::Error::PoolClosed),
    };
    let op_verify: OperationError<VerificationError> = OperationError::Failed(verify_rollback);
    let verify_cause = op_verify.diagnostic_cause();
    assert_eq!(
        verify_cause.code, "sqlx.database_error",
        "primary verification cause wins"
    );
    assert_eq!(
        verify_cause.sqlstate,
        SqlState::parse("42501"),
        "primary verification sqlstate"
    );
    assert_redacted(verify_cause);

    let rollback_only = VerificationError::Rollback {
        primary: None,
        source: SqlxFailure::from(db_error(Some("08006"))),
    };
    let rb_cause = rollback_only.diagnostic_cause();
    assert_eq!(
        rb_cause.code, "sqlx.verification_rollback_failed",
        "rollback-only code"
    );
    assert_eq!(
        rb_cause.sqlstate,
        SqlState::parse("08006"),
        "rollback-only sqlstate"
    );
}

#[cfg(feature = "test-support")]
#[test]
fn test_support_errors_implement_redacted_diagnostic() {
    use crate::diagnostic::sqlx_diagnostic_cause;
    use crate::test_support::{
        AcquisitionFailure, AmbientHostAddress, BodyFailure, FixtureError, FixtureReport,
        LeaseDatabaseMismatch,
    };

    let lease_err = sqlx::Error::Configuration(Box::new(LeaseDatabaseMismatch {}));
    assert_eq!(
        sqlx_diagnostic_cause(&lease_err).code,
        "sqlx.fixture_lease_database_mismatch",
        "lease mismatch sentinel"
    );
    let ambient_err = sqlx::Error::Configuration(Box::new(AmbientHostAddress {}));
    assert_eq!(
        sqlx_diagnostic_cause(&ambient_err).code,
        "sqlx.fixture_ambient_host_address",
        "ambient host sentinel"
    );

    let fixture = FixtureError::Observe(db_error(Some("22012")));
    assert_eq!(
        fixture.diagnostic_cause().sqlstate,
        SqlState::parse("22012"),
        "fixture sqlstate"
    );
    assert_redacted(fixture.diagnostic_cause());

    let acq = AcquisitionFailure::Configuration(Arc::new(ambient_err));
    assert_eq!(
        acq.diagnostic_cause().code,
        "sqlx.fixture_ambient_host_address",
        "acquisition config cause"
    );

    let report: FixtureReport<(), FixtureError> = FixtureReport {
        body: Err(BodyFailure::Returned(fixture)),
        acquisitions: Vec::new(),
        databases: Vec::new(),
        drain: Ok(()),
    };
    assert_eq!(
        report.diagnostic_cause().sqlstate,
        SqlState::parse("22012"),
        "report body cause"
    );

    let foreign_body: FixtureReport<(), sqlx::Error> = FixtureReport {
        body: Err(BodyFailure::Returned(db_error(Some("23505")))),
        acquisitions: Vec::new(),
        databases: Vec::new(),
        drain: Ok(()),
    };
    assert_eq!(
        foreign_body
            .diagnostic_cause_with(sqlx_diagnostic_cause)
            .sqlstate,
        SqlState::parse("23505"),
        "foreign body cause"
    );

    let cleanup_only: FixtureReport<(), ()> = FixtureReport {
        body: Ok(()),
        acquisitions: Vec::new(),
        databases: Vec::new(),
        drain: Err(FixtureError::InvalidBudget),
    };
    assert_eq!(
        cleanup_only
            .diagnostic_cause_with(|()| unreachable!("body succeeded"))
            .code,
        "sqlx.fixture_invalid_budget",
        "cleanup cause without a body diagnostic"
    );
}
