//! Facade re-exports keep core type identity and established module paths.
use std::any::TypeId;

#[test]
fn facade_reexports_keep_core_type_identity() {
    assert_eq!(
        TypeId::of::<batter::ConfigurationError>(),
        TypeId::of::<batter_core::ConfigurationError>()
    );
    assert_eq!(
        TypeId::of::<batter::RegistrationError>(),
        TypeId::of::<batter_core::RegistrationError>()
    );
}

#[test]
fn established_module_paths_remain_available() {
    let _: Option<batter::operation::Interruption> = None;
    let _: Option<batter::lifecycle::Readiness> = None;
    let _: Option<batter::startup::StartupOutcome<()>> = None;
    let _: Option<batter::PanicPayload> = None;
}

#[test]
fn facade_exposes_redacted_diagnostic_types_with_core_identity() {
    use batter::{ConfigurationError, DiagnosticCause, RedactedDiagnostic, SqlState};

    assert_eq!(
        TypeId::of::<DiagnosticCause>(),
        TypeId::of::<batter_core::DiagnosticCause>(),
        "facade DiagnosticCause shares batter_core identity"
    );
    assert_eq!(
        SqlState::parse("23505"),
        batter_core::SqlState::parse("23505"),
        "facade SqlState shares batter_core identity"
    );
    let cause: DiagnosticCause = ConfigurationError::InvalidReserve.diagnostic_cause();
    assert_eq!(
        cause.code, "configuration.invalid_reserve",
        "facade RedactedDiagnostic works from outside the crate"
    );
    assert_eq!(
        TypeId::of::<batter::lifecycle::EmptySupervisorError>(),
        TypeId::of::<batter_core::lifecycle::EmptySupervisorError>(),
        "facade EmptySupervisorError shares batter_core identity"
    );
    let second = std::time::Duration::from_secs(1);
    let cleanup = batter::cleanup::CleanupBudget::new(second, second, second).unwrap();
    let budget = batter::lifecycle::ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let Err(empty_err) = batter::lifecycle::Supervisor::new(budget).start_unapproved() else {
        panic!("empty supervisor must reject start_unapproved");
    };
    assert_eq!(
        empty_err.diagnostic_cause().code,
        "shutdown.empty_supervisor",
        "facade EmptySupervisorError implements RedactedDiagnostic"
    );
}

#[cfg(feature = "sqlx")]
#[test]
fn sqlx_facade_exposes_redacted_diagnostics() {
    use batter::RedactedDiagnostic;

    let cause = batter::sqlx::sqlx_diagnostic_cause(&sqlx::Error::PoolTimedOut);
    assert_eq!(
        cause.code, "sqlx.pool_timed_out",
        "facade sqlx helper extracts pool timeout"
    );
    let failure = batter::sqlx::SqlxFailure::from(sqlx::Error::PoolClosed);
    assert_eq!(
        failure.diagnostic_cause().code,
        "sqlx.pool_closed",
        "facade SqlxFailure implements RedactedDiagnostic"
    );
}

#[cfg(feature = "runledger")]
#[test]
fn runledger_facade_exposes_redacted_diagnostics() {
    use batter::RedactedDiagnostic;

    let error =
        batter::runledger::native::postgres::SchemaCompatibilityError::MissingMigrationHistory {
            required_first_migration_version: 202609050001,
        };
    let cause = error.diagnostic_cause();
    assert_eq!(
        cause.code, "runledger.schema_missing_migration_history",
        "facade SchemaCompatibilityError implements RedactedDiagnostic"
    );
    assert_eq!(
        cause.migration,
        Some(202609050001),
        "facade SchemaCompatibilityError preserves migration version"
    );
    let job_cause =
        batter::runledger::native::core::jobs::JobExecutionError::LeaseLost.diagnostic_cause();
    assert_eq!(
        job_cause.code, "job.lease_owner_mismatch",
        "facade JobExecutionError implements RedactedDiagnostic"
    );
}

#[cfg(feature = "at-rest")]
#[test]
fn at_rest_facade_exposes_redacted_diagnostics() {
    use batter::RedactedDiagnostic;

    let cause = batter::at_rest::Error::AuthenticationFailed.diagnostic_cause();
    assert_eq!(
        cause.code, "at_rest.authentication_failed",
        "facade at-rest Error implements RedactedDiagnostic"
    );
}

#[cfg(feature = "runlimit")]
#[test]
fn runlimit_facade_exposes_redacted_diagnostics() {
    use batter::RedactedDiagnostic;
    use batter::runlimit::native::{FixedWindowPolicy, PolicyId, ScopeId};

    let error = FixedWindowPolicy::new(
        PolicyId::new("login").expect("valid policy id"),
        ScopeId::new("ip").expect("valid scope id"),
        0,
        std::time::Duration::from_secs(60),
    )
    .expect_err("a zero limit is rejected");
    assert_eq!(
        error.diagnostic_cause().code,
        "runlimit.fixed_window_zero_limit",
        "facade Runlimit PolicyError implements RedactedDiagnostic"
    );
}
