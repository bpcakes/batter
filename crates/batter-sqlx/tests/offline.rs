//! SQLx behavior that needs no database: redaction, inert calls and closed pools.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
use batter_core::{
    lifecycle::{ShutdownBudget, Supervisor},
    operation::{Interruption, OperationError},
};
use batter_sqlx::verification::{
    AuthorityPolicyBuilder, DiscoveryScope, ExactRoleManifest, Identifier, MigrationExpectation,
    QualifiedName, SchemaInspectionPolicy, SqlxLedgerMode, SqlxMigrationManifest, VerificationPlan,
    verify, verify_exact_role, verify_sqlx_migrations,
};
use batter_sqlx::{FailureClass, PgLease, SqlxFailure, probe};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{error::Error, time::Duration};

// Shared live support, compiled here for result combination and the observation clock.
#[allow(
    dead_code,
    unused_imports,
    unused_macros,
    reason = "the offline target uses the result combination and observation clock of the shared live support"
)]
mod support;

#[test]
fn explicit_urls_admit_both_postgres_schemes_and_preserve_unix_sockets() {
    use batter_sqlx::low_level::explicit_connect_options;
    for scheme in ["postgres", "postgresql"] {
        let options =
            explicit_connect_options(&format!("{scheme}://owner@%2Ftmp/fixture")).unwrap();
        assert_eq!(options.get_database(), Some("fixture"));
        assert_eq!(
            options.get_socket().unwrap().as_path(),
            std::path::Path::new("/tmp")
        );
    }
    for input in [
        "http://owner:secret@localhost/fixture",
        "postgres:fixture",
        "postgres:/fixture",
    ] {
        let error = explicit_connect_options(input).unwrap_err();
        assert!(matches!(error, sqlx::Error::Configuration(_)));
        assert!(!error.to_string().contains("secret"));
    }
}

#[test]
fn diagnostics_hide_contents_and_keep_the_native_cause() {
    let error = SqlxFailure::from(sqlx::Error::Protocol("secret-protocol-marker".into()));
    assert_eq!(error.class(), FailureClass::Transport);
    assert!(!format!("{error:?} {error}").contains("secret-protocol-marker"));
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<sqlx::Error>()
        .unwrap();
    assert!(std::ptr::eq(source, error.native()));
    assert!(
        matches!(error.into_native(), sqlx::Error::Protocol(text) if text == "secret-protocol-marker")
    );
    // Text that sounds transient never overrides the native variant.
    let error = SqlxFailure::from(sqlx::Error::InvalidArgument(
        "retry transient timeout".into(),
    ));
    assert_eq!(error.class(), FailureClass::Other);
    assert_eq!(
        SqlxFailure::from(sqlx::Error::PoolTimedOut).class(),
        FailureClass::PoolUnavailable
    );
}

fn lazy_pool() -> sqlx::PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://unused:secret-url-marker@127.0.0.1:1/unused")
        .unwrap()
}

#[tokio::test]
async fn inert_and_interrupted_calls_do_not_acquire() {
    let pool = lazy_pool();
    let owner = batter_core::operation::OperationOwner::new(Duration::from_secs(1)).unwrap();
    let context = owner.context().clone();
    drop(PgLease::acquire(&pool, &context));
    drop(probe(&pool, &context));
    owner.cancel();
    assert!(matches!(
        PgLease::acquire(&pool, &context).await,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
    assert!(matches!(
        probe(&pool, &context).await,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
    assert_eq!(pool.size(), 0);
    let expired = batter_core::operation::OperationOwner::at(
        batter_core::operation::RootDeadline::at(tokio::time::Instant::now()),
    )
    .into_context();
    assert!(matches!(
        probe(&pool, &expired).await,
        Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
    ));
    pool.close().await;
}

#[tokio::test]
async fn interrupted_valid_plans_do_not_acquire() {
    let pool = lazy_pool();
    let ledger = SqlxMigrationManifest::new(
        QualifiedName::new("public", "_sqlx_migrations").unwrap(),
        SqlxLedgerMode::Exact,
        [MigrationExpectation::new(1, [1])],
    )
    .unwrap();
    let schema = SchemaInspectionPolicy::canonical([Identifier::new("service").unwrap()]).unwrap();
    let role = ExactRoleManifest::new(
        Identifier::new("service").unwrap(),
        DiscoveryScope::Declared,
    )
    .unwrap()
    .compile()
    .unwrap();
    let owner = batter_core::operation::OperationOwner::new(Duration::from_secs(1)).unwrap();
    owner.cancel();
    let context = owner.context().clone();
    assert!(matches!(
        verify_sqlx_migrations(&pool, &context, &ledger).await,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
    assert!(matches!(
        verify_exact_role(&pool, &context, &role).await,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
    assert!(matches!(
        verify(
            &pool,
            &context,
            VerificationPlan::schema_inspection(&schema)
        )
        .await,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
    assert_eq!(pool.size(), 0);
    pool.close().await;
}

#[test]
fn invalid_policy_drafts_fail_before_an_executable_value_exists() {
    let mut draft = AuthorityPolicyBuilder::default();
    draft
        .required_privileges
        .push(batter_sqlx::verification::RequiredPrivilege {
            object: batter_sqlx::verification::PublicObject::Database,
            privilege: batter_sqlx::verification::ObjectPrivilege::Execute,
        });
    assert_eq!(
        draft.build(),
        Err(batter_sqlx::verification::PolicyError::InvalidObjectPrivilege)
    );
}

#[tokio::test]
async fn closed_pool_failure_is_native_and_distinct_from_interruption() {
    let pool = lazy_pool();
    pool.close().await;
    let context = batter_core::operation::OperationOwner::new(Duration::from_secs(1))
        .unwrap()
        .into_context();
    let Err(OperationError::Failed(error)) = probe(&pool, &context).await else {
        panic!("expected native failure")
    };
    assert!(matches!(error.native(), sqlx::Error::PoolClosed));
    assert_eq!(error.class(), FailureClass::PoolUnavailable);
}

#[tokio::test]
async fn rejected_registration_retains_caller_pool_ownership() {
    let pool = lazy_pool();
    let second = Duration::from_secs(1);
    let cleanup = batter_core::cleanup::CleanupBudget::new(second, second, second).unwrap();
    let mut supervisor =
        Supervisor::new(ShutdownBudget::new(second, second, second, cleanup).unwrap());
    assert!(register_pool_close(&mut supervisor, "", &pool).is_err());
    assert!(!pool.is_closed());
    register_pool_close(&mut supervisor, "pool", &pool).unwrap();
    assert!(register_pool_close(&mut supervisor, "pool", &pool).is_err());
    let report = supervisor.take_cleanup().close(cleanup).await;
    assert!(report.is_success());
    assert_eq!(report.records.len(), 1);
    assert!(pool.is_closed());
}

#[tokio::test]
async fn slot_owned_pool_registers_close_before_return() {
    let second = Duration::from_secs(1);
    let budget = batter_core::cleanup::CleanupBudget::new(second, second, second).unwrap();
    let mut cleanup = batter_core::cleanup::CleanupStack::new();
    let pool = pool_in(
        cleanup.reserve("pool").unwrap(),
        PgPoolOptions::new(),
        PgConnectOptions::new()
            .host("127.0.0.1")
            .port(1)
            .username("unused")
            .database("unused"),
    );
    let retained = pool.clone();
    let report = cleanup.close(budget).await;
    assert!(report.is_success());
    assert_eq!(report.records.len(), 1);
    assert_eq!(report.records[0].name, "pool");
    assert!(retained.is_closed());
    assert!(matches!(
        retained.acquire().await,
        Err(sqlx::Error::PoolClosed)
    ));
}

#[test]
fn reservation_rejection_precedes_pool_construction() {
    let mut cleanup = batter_core::cleanup::CleanupStack::new();
    assert!(cleanup.reserve("").is_err());
    let first = cleanup.reserve("pool").unwrap();
    first.register(|| async { Ok(()) });
    assert!(cleanup.reserve("pool").is_err());
}

#[test]
fn legacy_registration_signature_remains_exact() {
    let _: fn(
        &mut Supervisor,
        &'static str,
        &sqlx::PgPool,
    ) -> Result<(), batter_core::RegistrationError> = register_pool_close;
}

use batter_sqlx::low_level::pool_in;
use batter_sqlx::low_level::register_pool_close;

/// The live decision runner combines its three step results (the body's, the
/// pool close's and the schema removal's) with `support::Steps`. Combining keeps
/// every error, in step order.
#[test]
fn decision_runner_steps_keep_every_error_when_combined() {
    let failed = |message: &str| -> support::Result {
        Err(std::io::Error::other(message.to_owned()).into())
    };
    let steps = support::Steps {
        body: failed("body"),
        closed: failed("closed"),
        removed: failed("removed"),
    };
    let combined = steps.combined();
    let kept: Vec<String> = combined
        .as_ref()
        .err()
        .map(|error| {
            support::errors(error)
                .iter()
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(kept, ["body", "closed", "removed"]);
}

#[tokio::test(start_paused = true)]
async fn final_observation_cannot_outlive_its_remaining_budget() {
    use std::{pin::pin, time::Duration};
    use tokio::{sync::Notify, time::advance};

    // Put the observation deadline between timer ticks. Even a pending sample
    // must finish on the first poll at expiry, before the timer wakes it.
    advance(Duration::from_micros(500)).await;
    for ready_at_expiry in [false, true] {
        let deadline = tokio::time::Instant::now() + support::OBSERVE;
        let mut tick = pin!(tokio::time::sleep_until(deadline));
        assert!(futures_util::poll!(&mut tick).is_pending());
        let release = Notify::new();
        let mut samples = 0;
        let mut observation = pin!(support::observe("observation expired", async || {
            samples += 1;
            if samples == 1 {
                return Ok(None);
            }
            release.notified().await;
            Ok(Some(()))
        }));
        assert!(futures_util::poll!(&mut observation).is_pending());
        let remaining = Duration::from_millis(1);
        advance(support::OBSERVE - remaining).await;
        assert!(futures_util::poll!(&mut observation).is_pending());
        advance(remaining).await;
        assert!(futures_util::poll!(&mut tick).is_pending());
        if ready_at_expiry {
            release.notify_one();
        }
        let std::task::Poll::Ready(Err(error)) = futures_util::poll!(&mut observation) else {
            panic!("the observation must fail at its deadline");
        };
        assert_eq!(error.to_string(), "observation expired");
    }
}
