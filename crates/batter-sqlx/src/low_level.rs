//! Low-level caller-owned pool and transaction primitives; prefer [`crate::pool_in`] and
//! [`crate::run_atomic`]. Callers own cleanup registration and remote outcome reconciliation.
use crate::{
    PgLease, PgProfiledPool, PgScopedSql, PgSessionProfile, SendFuture, SqlxFailure,
    managed::{
        AppliedManagedObjects, ConnectionDisposition, ManagedApplyError, ManagedApplyWithError,
        ManagedObjectManifest,
    },
    migration::NoTxMigrationPolicy,
};
use batter_core::{RegistrationError, cleanup::CleanupSlot, lifecycle::Supervisor};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub use crate::atomic::PgAtomicTransaction;
/// Unstable macro support. Direct callers must verify the SQL, bind types, and result shape themselves.
#[doc(hidden)]
pub use crate::decision_read::macro_support as __decision_query;
pub use crate::managed::apply::late::migrate_and_apply_with_late_triggers_allowing_no_tx_replay;

/// Connect a caller-owned profiled pool without registering cleanup; prefer [`crate::pool_in`].
/// The caller must close the pool after dependents stop, including on initialization failure.
pub async fn connect_profiled_pool(
    options: PgConnectOptions,
    profile: PgSessionProfile,
    max_connections: u32,
) -> Result<PgProfiledPool, sqlx::Error> {
    PgProfiledPool::connect(options, profile, max_connections).await
}

/// Construct a caller-owned lazy profiled pool without registering cleanup; prefer
/// [`crate::pool_in`]. Reserve and register closure before yielding; proves no connectivity.
/// Overrides `test_before_acquire(false)` because `before_acquire` runs live profile verification.
pub fn connect_profiled_pool_lazy(
    options: PgConnectOptions,
    profile: PgSessionProfile,
    pool_options: PgPoolOptions,
) -> Result<PgProfiledPool, sqlx::Error> {
    PgProfiledPool::connect_lazy(options, profile, pool_options)
}

/// Construct an unprofiled native `PgPool` with caller hooks and register [`PgPool::close`]
/// in the pre-reserved `slot`; prefer [`crate::pool_in`]. Requires a live Tokio runtime and
/// proves neither connectivity nor remote server-session termination.
///
/// ```no_run
/// use batter_core::cleanup::{CleanupBudget, CleanupStack};
/// use batter_sqlx::low_level::pool_in;
/// use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
/// use std::time::Duration;
/// # async fn example() -> Result<(), batter_core::RegistrationError> {
/// let mut cleanup = CleanupStack::new();
/// let pool = pool_in(
///     cleanup.reserve("postgres.pool")?,
///     PgPoolOptions::new(),
///     PgConnectOptions::new(),
/// );
/// // Perform an explicit query or `batter_sqlx::probe` before readiness.
/// # drop(pool);
/// # let second = Duration::from_secs(1);
/// # let budget = CleanupBudget::new(second, second, second).unwrap();
/// # assert!(cleanup.close(budget).await.is_success());
/// # Ok(()) }
/// ```
pub fn pool_in(
    slot: CleanupSlot<'_>,
    pool_options: PgPoolOptions,
    connect_options: PgConnectOptions,
) -> PgPool {
    let pool = pool_options.connect_lazy_with(connect_options);
    let closing = pool.clone();
    slot.register(move || async move {
        closing.close().await;
        Ok(())
    });
    pool
}

/// Register native pool closure on `supervisor`'s LIFO cleanup stack; prefer
/// [`crate::pool_in`]. If registration fails, the caller still owns and must close `pool`.
pub fn register_pool_close(
    supervisor: &mut Supervisor,
    name: &'static str,
    pool: &PgPool,
) -> Result<(), RegistrationError> {
    let pool = pool.clone();
    supervisor.on_cleanup(name, move || async move {
        pool.close().await;
        Ok(())
    })
}

/// Apply a SQLx migration bundle while allowing driver-level resend of `no_tx` migrations;
/// prefer [`PgLease::migrate`]. Callers must ensure every `no_tx` migration is idempotent.
pub async fn migrate_allowing_no_tx_replay(
    lease: PgLease,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), SqlxFailure> {
    lease
        .migrate_with_policy(migrator, NoTxMigrationPolicy::AllowDriverReplay)
        .await
}

/// Commit each pending migration, then apply managed objects in a separate transaction,
/// allowing `no_tx` resend (see [`migrate_allowing_no_tx_replay`]); prefer
/// [`PgLease::migrate_and_apply`]. Committed migrations and executed `no_tx` statements survive errors.
pub async fn migrate_and_apply_allowing_no_tx_replay(
    lease: PgLease,
    migrator: &sqlx::migrate::Migrator,
    manifest: &ManagedObjectManifest,
) -> Result<AppliedManagedObjects, ManagedApplyError> {
    let operation: SendFuture<'_, _> = Box::pin(crate::managed::migrate_and_apply(
        lease,
        migrator,
        manifest,
        async |_, _| Ok(()),
        ConnectionDisposition::ReturnToPool,
        NoTxMigrationPolicy::AllowDriverReplay,
    ));
    operation.await
}

/// Commit each pending migration, then apply managed objects and run scoped SQL together in
/// a separate transaction while allowing `no_tx` resend (see [`migrate_allowing_no_tx_replay`]);
/// prefer [`PgLease::migrate_and_apply_with`]. Committed migrations and `no_tx` statements survive errors.
pub async fn migrate_and_apply_with_allowing_no_tx_replay<E>(
    lease: PgLease,
    migrator: &sqlx::migrate::Migrator,
    manifest: &ManagedObjectManifest,
    work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<(), E>,
) -> Result<AppliedManagedObjects, ManagedApplyWithError<E>> {
    Box::pin(crate::managed::application::migrate_and_apply_with(
        lease,
        migrator,
        manifest,
        work,
        NoTxMigrationPolicy::AllowDriverReplay,
    ))
    .await
}
