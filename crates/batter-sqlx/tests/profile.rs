//! Session profile validation, exact timeouts and pool event redaction.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[path = "profile/hook_events.rs"]
mod hook_events;
#[path = "profile/methods.rs"]
mod methods;
#[path = "profile/one_scope_wire.rs"]
mod one_scope_wire;
#[path = "profile/reset_wire.rs"]
mod reset_wire;

use batter_sqlx::{PgSessionProfile, PgSessionTimeouts};
use hook_events::HookEvents;
use std::time::Duration;
use tracing_subscriber::prelude::*;

#[test]
fn redaction_control_checks_all_pool_events() -> Result<(), batter_core::BoxError> {
    const MARKER: &str = "profile-secret-marker-not-a-timezone";
    for hook in [
        "error from `before_acquire`",
        "error returned from after_connect",
    ] {
        let events = HookEvents::default();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(events.clone()));
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::error!(target: "sqlx::pool::test", "{hook}: PostgreSQL operation failed");
        });
        events.assert_redacted(hook, &[MARKER])?;
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::error!(target: "sqlx::pool::test", marker = MARKER, "additional pool diagnostic");
        });
        assert!(
            events.assert_redacted(hook, &[MARKER]).is_err(),
            "marker in another pool event escaped the redaction control",
        );
        events.assert_hook_redacted(hook, &[MARKER])?;
    }
    Ok(())
}

fn profile(schemas: Vec<String>) -> Result<PgSessionProfile, batter_sqlx::PgProfileError> {
    let timeouts = PgSessionTimeouts::new(
        Duration::from_secs(30),
        Duration::from_secs(1),
        Duration::from_secs(10),
        Duration::from_secs(60),
    )?;
    PgSessionProfile::new("login", "serving", schemas, timeouts)
}

#[test]
fn rejects_empty_reserved_and_truncated_identifiers() {
    for schemas in [
        vec![],
        vec![String::new()],
        vec!["pg_temp".into()],
        vec!["pg_catalog".into()],
        vec!["information_schema".into()],
        vec!["x".repeat(64)],
        vec!["bad\0name".into()],
    ] {
        assert!(profile(schemas).is_err());
    }
    let result = PgSessionProfile::new(
        "",
        "private-serving",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    );
    assert!(result.is_err());
    assert!(!format!("{result:?}").contains("private"));
}

#[test]
fn settings_cannot_override_owned_authority_or_transaction_parameters() {
    for name in [
        "role",
        "session_authorization",
        "search_path",
        "statement_timeout",
        "lock_timeout",
        "idle_in_transaction_session_timeout",
        "transaction_timeout",
        "Idle_In_Transaction_Session_Timeout",
        "TRANSACTION_TIMEOUT",
        "default_transaction_read_only",
        "default_transaction_isolation",
        "row_security",
        "app..tenant",
    ] {
        assert!(
            profile(vec!["public".into()])
                .unwrap()
                .with_setting(name, "value")
                .is_err()
        );
    }
    let tenant = profile(vec!["app".into()])
        .unwrap()
        .with_setting("app.tenant", "secret-tenant")
        .unwrap();
    assert!(!format!("{tenant:?}").contains("secret"));
    assert!(tenant.with_setting("app.tenant", "another").is_err());
}

#[test]
fn timeouts_are_exact_bounded_milliseconds() {
    let disabled = PgSessionTimeouts::disabled();
    assert_eq!(disabled.statement(), Duration::ZERO);
    assert_eq!(disabled.lock(), Duration::ZERO);
    assert_eq!(disabled.idle_in_transaction(), Duration::ZERO);
    assert_eq!(disabled.transaction(), Duration::ZERO);
    assert_eq!(
        PgSessionTimeouts::new(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
        )
        .unwrap(),
        disabled
    );
    let configured = PgSessionTimeouts::new(
        Duration::from_secs(30),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(60),
    )
    .unwrap();
    assert_eq!(configured.statement(), Duration::from_secs(30));
    assert_eq!(configured.lock(), Duration::from_secs(5));
    assert_eq!(configured.idle_in_transaction(), Duration::from_secs(10));
    assert_eq!(configured.transaction(), Duration::from_secs(60));
    assert_eq!(
        PgSessionProfile::new("login", "serving", vec!["public".into()], configured)
            .unwrap()
            .timeouts(),
        configured
    );

    for field in 0..4 {
        for (value, valid) in [
            (Duration::ZERO, true),
            (Duration::from_millis(1), true),
            (Duration::from_millis(i32::MAX as u64), true),
            (Duration::from_millis(i32::MAX as u64 + 1), false),
            (Duration::from_nanos(1), false),
            (Duration::from_micros(1_001), false),
        ] {
            let mut timeouts = [Duration::ZERO; 4];
            timeouts[field] = value;
            let result = PgSessionTimeouts::new(timeouts[0], timeouts[1], timeouts[2], timeouts[3]);
            assert_eq!(result.is_ok(), valid, "field {field}, value {value:?}");
        }
    }
}

#[test]
fn setting_keys_are_case_insensitive_and_duplicates_are_rejected() {
    for (lower, upper) in [
        ("app.tenant", "APP.TENANT"),
        ("timezone", "TimeZone"),
        ("application_name", "APPLICATION_NAME"),
    ] {
        for (first, second) in [(lower, upper), (upper, lower)] {
            for value in ["first", "different"] {
                assert!(
                    profile(vec!["public".into()])
                        .unwrap()
                        .with_setting(first, "first")
                        .unwrap()
                        .with_setting(second, value)
                        .is_err(),
                    "case-variant duplicate accepted: {first}, {second}"
                );
            }
        }
    }
    for forbidden in ["ROLE", "Search_Path", "Statement_Timeout", "ROW_SECURITY"] {
        assert!(
            profile(vec!["public".into()])
                .unwrap()
                .with_setting(forbidden, "value")
                .is_err()
        );
    }
}

#[tokio::test]
async fn profiled_pool_rejects_zero_capacity_before_connecting() {
    let options = "postgres://login@127.0.0.1:1/unused".parse().unwrap();
    assert!(matches!(
        batter_sqlx::low_level::connect_profiled_pool(
            options,
            profile(vec!["public".into()]).unwrap(),
            0
        )
        .await,
        Err(sqlx::Error::Protocol(_))
    ));
}
