//! PostgreSQL 18 contracts for owned scopes; included in the explicit live runner.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[path = "atomic_live/cancellation.rs"]
mod cancellation;
#[path = "atomic_live/commit.rs"]
mod commit;
#[path = "atomic_live/commit_submission.rs"]
mod commit_submission;
#[path = "atomic_live/decision_backend.rs"]
mod decision_backend;
#[path = "atomic_live/decision_read.rs"]
mod decision_read;
#[path = "atomic_live/decision_schema.rs"]
mod decision_schema;
#[path = "atomic_live/decision_table.rs"]
mod decision_table;
#[path = "atomic_live/decision_types.rs"]
mod decision_types;
#[path = "atomic_live/fail_fast.rs"]
mod fail_fast;
#[path = "atomic_live/fail_fast_context.rs"]
mod fail_fast_context;
#[path = "atomic_live/fail_fast_loss.rs"]
mod fail_fast_loss;
#[path = "atomic_live/fail_fast_profile.rs"]
mod fail_fast_profile;
#[path = "atomic_live/poison.rs"]
mod poison;
#[path = "atomic_live/policy.rs"]
mod policy;
#[path = "atomic_live/policy_cancellation.rs"]
mod policy_cancellation;
#[path = "atomic_live/policy_context.rs"]
mod policy_context;
#[path = "atomic_live/probe_notifications.rs"]
mod probe_notifications;
#[path = "atomic_live/profile.rs"]
mod profile;
#[path = "atomic_live/profile_batch.rs"]
mod profile_batch;
#[path = "profile/hook_events.rs"]
mod profile_hook_events;
#[path = "atomic_live/profile_login.rs"]
mod profile_login;
#[path = "atomic_live/profile_timeout_drift.rs"]
mod profile_timeout_drift;
#[path = "atomic_live/profile_timeout_expiry.rs"]
mod profile_timeout_expiry;
#[path = "atomic_live/profile_timeouts.rs"]
mod profile_timeouts;
#[path = "atomic_live/profiled_pool.rs"]
mod profiled_pool;
#[path = "atomic_live/profiled_pool_drift.rs"]
mod profiled_pool_drift;
#[path = "atomic_live/query_helpers.rs"]
mod query_helpers;
#[path = "atomic_live/query_pool.rs"]
mod query_pool;
#[path = "atomic_live/recovery_probe.rs"]
mod recovery_probe;
#[path = "atomic_live/rerun.rs"]
mod rerun;
#[path = "atomic_live/rerun_rules.rs"]
mod rerun_rules;
#[path = "atomic_live/runner.rs"]
mod runner;
#[path = "atomic_live/savepoint_identity.rs"]
mod savepoint_identity;
#[path = "atomic_live/session_state.rs"]
mod session_state;
#[path = "atomic_live/session_tampering.rs"]
mod session_tampering;
#[path = "atomic_live/snapshots.rs"]
mod snapshots;
mod support;
#[path = "atomic_live/transactions.rs"]
mod transactions;
#[path = "atomic_live/validation.rs"]
mod validation;
#[path = "atomic_live/validation_drift.rs"]
mod validation_drift;

use batter_sqlx::{PgScopedSql, low_level::PgAtomicTransaction};
use futures_util::FutureExt;
use support::{Fixture, Result};

// Run a live case body, turning a failed assertion (a panic) into an error so
// the caller's session close, table drop and fixture teardown still run and
// their own failures are retained beside it. The panic message is already in
// the test output; the payload is not kept.
async fn unwound(body: impl Future<Output = Result>) -> Result {
    match std::panic::AssertUnwindSafe(body).catch_unwind().await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::other("live case body panicked").into()),
    }
}

async fn fixture() -> Result<Fixture> {
    versioned_fixture().await
}

async fn versioned_fixture<T>() -> Result<Fixture<T>> {
    let mut fixture = Fixture::new().await?;
    let version: String = sqlx::query_scalar("SHOW server_version")
        .fetch_one(&mut fixture.observer)
        .await?;
    let number: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(&mut fixture.observer)
        .await?;
    assert_eq!(number.parse::<u32>()? / 10_000, 18);
    eprintln!("owned-scope PostgreSQL server_version={version}");
    Ok(fixture)
}

async fn pid(sql: &mut PgScopedSql<'_>) -> std::result::Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(sql.executor())
        .await
}

async fn transaction(pool: &sqlx::PgPool) -> Result<(PgAtomicTransaction, i32)> {
    Ok(PgAtomicTransaction::begin(pool)
        .await?
        .application(async |sql| pid(sql).await)
        .await?)
}

async fn replacement(pool: &sqlx::PgPool, previous: i32) -> Result {
    let next: i32 =
        support::bounded(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(pool)).await??;
    assert_ne!(
        next, previous,
        "terminal owner returned its connection to the pool"
    );
    Ok(())
}
