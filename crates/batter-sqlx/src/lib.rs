//! Atomic PostgreSQL 18+ workflows ([`run_atomic`], [`run_atomic_with`]), read-only snapshots
//! ([`PgReadOnlySnapshot`]), and [`PgDecisionRead`] queries. Low-level [`PgLease`] disposition
//! and [`low_level`] pool hooks do not prove remote rollback or authorize automatic retries.
//!
//! ```no_run
//! # async fn example(pool: &sqlx::PgPool) -> Result<i64, Box<dyn std::error::Error>> {
//! let id = batter_sqlx::run_atomic(pool, async |scope| {
//!     scope.application(async |sql| {
//!         sqlx::query_scalar::<_, i64>("INSERT INTO records DEFAULT VALUES RETURNING id")
//!             .fetch_one(sql.executor()).await
//!     }).await
//! }).await?;
//! # Ok(id) }
//! ```
#![forbid(unsafe_code)]

use crate::managed::ConnectionDisposition;

mod atomic;
mod atomic_context;
mod atomic_policy;
mod atomic_runner;
mod decision_read;
mod diagnostic;
mod failure;
mod migration;
mod native_query;
mod pooled_query;
mod profile;
mod profiled_pool;
mod session;
mod snapshot;

pub mod managed;
pub mod verification;

pub use atomic::{
    CommitUnconfirmed, PgCommitConfirmed, PgRollbackConfirmed, PgScopeError, PgScopeFailure,
    PgScopeLoss, PgScopedSql, PgTransactionError,
};
pub use atomic_context::{run_atomic_in, run_atomic_profiled_in};
pub use atomic_policy::{
    PgFailurePolicy, PgPolicyScope, PgScopeRolledBack, run_atomic_fail_fast_with,
    run_atomic_fail_fast_with_in, run_atomic_profiled_fail_fast_with,
    run_atomic_profiled_fail_fast_with_in, run_atomic_profiled_pool_fail_fast_with,
    run_atomic_profiled_pool_with, run_atomic_profiled_with, run_atomic_profiled_with_in,
    run_atomic_with, run_atomic_with_in,
};
pub use atomic_runner::{
    PgAtomicError, PgAtomicScope, PgAtomicUncertainty, run_atomic, run_atomic_profiled,
    run_atomic_profiled_pool,
};
/// Caller-owned transactions and pools. These entry points require explicit
/// completion/cleanup and are not equivalent to the protected runners or [`pool_in`].
pub mod low_level;
pub use decision_read::{
    PgCheckedExecute, PgCheckedScalar, PgDecisionBind, PgDecisionBindable, PgDecisionColumn,
    PgDecisionDecode, PgDecisionError, PgDecisionExecute, PgDecisionMap, PgDecisionQuery,
    PgDecisionRead, PgDecisionScalar, PgDecisionStage, PgDecisionTryMap, try_get_unique,
};
pub use diagnostic::{migrate_diagnostic_cause, sqlx_diagnostic_cause};
pub use failure::{FailureClass, SqlxFailure};
pub use migration::NonTransactionalMigration;
use migration::{NoTxMigrationPolicy, validate_migrator};
pub use native_query::PgNativeQuery;
pub use pooled_query::PgQueryHandle;
pub use profile::{PgProfileError, PgSessionProfile, PgSessionTimeouts};
pub use profiled_pool::PgProfiledPool;
use session::PoolReturnReady;
pub use session::{PgExecutor, PgSession};
pub use snapshot::{PgReadOnlySnapshot, PgReadOnlySql, PgSnapshotError};

use batter_core::{
    cleanup::CleanupSlot,
    operation::{OperationContext, OperationError},
};
use sqlx::{
    PgConnection, PgPool, Postgres,
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{future::Future, pin::Pin};

pub(crate) type SendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) fn acquire(
    pool: &PgPool,
) -> SendFuture<'static, Result<PoolConnection<Postgres>, sqlx::Error>> {
    Box::pin(pool.acquire())
}

/// Retired on drop unless proven idle or released by a profiled atomic runner after commit.
/// Keep inside the bounded operation future; [`Self::with_retiring_connection`] always
/// retires it, and upstream SQLx may still replay outside transactions on `26000`/`0A000`.
///
/// ```compile_fail,E0624
/// fn cannot_return_directly(lease: batter_sqlx::PgLease) {
///     lease.return_to_pool();
/// }
/// ```
#[must_use = "keep the lease inside the bounded operation and choose a consuming disposition method"]
pub struct PgLease {
    connection: Option<PoolConnection<Postgres>>,
}

impl PgLease {
    /// Acquire a `PgLease` under the active deadline and cancellation lineage; never-polled or
    /// already-interrupted calls do not acquire.
    pub async fn acquire(
        pool: &PgPool,
        context: &OperationContext,
    ) -> Result<Self, OperationError<SqlxFailure>> {
        let acquisition: SendFuture<'_, _> = Box::pin(context.run("postgres.acquire", |_| async {
            let connection = pool.acquire().await.map_err(SqlxFailure::from)?;
            Ok(Self {
                connection: Some(connection),
            })
        }));
        acquisition.await
    }

    fn connection_mut(&mut self) -> &mut PgConnection {
        self.connection.as_mut().expect("live lease")
    }

    /// Consume the lease to run work on an opaque SQL session that retires on every outcome,
    /// including success, error, cancellation, deadline, and unwinding.
    ///
    /// ```no_run
    /// use batter_core::operation::OperationContext;
    /// use batter_sqlx::{PgLease, SqlxFailure};
    /// use sqlx::PgPool;
    /// # async fn example(pool: &PgPool, ctx: &OperationContext) -> Result<i32, Box<dyn std::error::Error>> {
    /// let lease = PgLease::acquire(pool, ctx).await?;
    /// let backend = lease.with_retiring_connection(async |session| {
    ///     sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
    ///         .fetch_one(session.executor())
    ///         .await
    ///         .map_err(SqlxFailure::from)
    /// }).await?;
    /// # Ok(backend) }
    /// ```
    ///
    /// ```compile_fail,E0599
    /// fn cannot_borrow_for_later_disposition(mut lease: batter_sqlx::PgLease) {
    ///     let _ = lease.connection();
    /// }
    /// ```
    pub async fn with_retiring_connection<T>(
        mut self,
        work: impl AsyncFnOnce(&mut PgSession<'_>) -> T,
    ) -> T {
        let mut session = PgSession::new(self.connection_mut());
        work(&mut session).await
    }

    /// Run work on the leased session: `Ok` attempts an idle-state `BEGIN`/`ROLLBACK` handshake
    /// before pool return, while `Err`, drop, or failed cleanup retires the connection.
    /// A failed cleanup still returns `Ok` (while retiring); arbitrary session state is not reset.
    ///
    /// ```no_run
    /// use batter_core::operation::OperationContext;
    /// use batter_sqlx::{PgLease, SqlxFailure};
    /// use sqlx::PgPool;
    /// # async fn example(pool: &PgPool, ctx: &OperationContext) -> Result<i64, Box<dyn std::error::Error>> {
    /// let lease = PgLease::acquire(pool, ctx).await?;
    /// let count = ctx.run("accounts.count", |_| lease.with_connection(async |session| {
    ///     sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
    ///         .fetch_one(session.executor())
    ///         .await
    ///         .map_err(SqlxFailure::from)
    /// })).await?;
    /// # Ok(count) }
    /// ```
    pub async fn with_connection<T, E>(
        mut self,
        work: impl AsyncFnOnce(&mut PgSession<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let outcome = work(&mut PgSession::new(self.connection_mut())).await;
        self.finish_query(if outcome.is_ok() {
            CompletionStatus::Succeeded
        } else {
            CompletionStatus::Failed
        })
        .await;
        outcome
    }

    async fn finish_query(mut self, success: CompletionStatus) {
        let success = success == CompletionStatus::Succeeded;
        if success {
            let ready = PgSession::new(self.connection_mut())
                .prepare_pool_return()
                .await;
            if let Some(ready) = ready {
                self.return_to_pool(ready);
            }
        }
    }

    /// Apply a SQLx migration bundle on this lease, returning to the pool only after clean
    /// completion and idle verification. Rejects `no_tx` forward migrations before sending SQL
    /// with [`NonTransactionalMigration`] inside [`SqlxFailure`] (`sqlx::Error::Configuration`).
    pub async fn migrate(self, migrator: &sqlx::migrate::Migrator) -> Result<(), SqlxFailure> {
        self.migrate_with_policy(migrator, NoTxMigrationPolicy::Reject)
            .await
    }

    pub(crate) async fn migrate_with_policy(
        self,
        migrator: &sqlx::migrate::Migrator,
        no_tx: NoTxMigrationPolicy,
    ) -> Result<(), SqlxFailure> {
        validate_migrator(migrator, no_tx)?;
        self.with_connection(async |session| {
            migrator
                .run_direct(None, session.native_connection(), false)
                .await
                .map_err(sqlx::Error::from)
                .map_err(SqlxFailure::from)
        })
        .await
    }

    /// Commit each pending SQLx migration, then apply a [`managed::ManagedObjectManifest`] in
    /// a separate transaction while holding one ledger advisory lock across both. Rejects `no_tx`
    /// migrations via [`NonTransactionalMigration`] before running any.
    ///
    /// # Errors
    ///
    /// Migrations that already committed (including one in progress on transport failure or
    /// interruption) stay committed on every error or interruption, including
    /// [`managed::ManagedApplyError::Release`]. Managed changes roll back, except that
    /// [`managed::ManagedApplyError::CommitUnconfirmed`] and interruption leave them uncertain.
    /// Any error, interruption, or post-commit unlock failure retires the connection.
    ///
    /// ```no_run
    /// use batter_core::operation::OperationContext;
    /// use batter_sqlx::{PgLease, managed::ManagedObjectManifest};
    /// # async fn setup(pool: &sqlx::PgPool, context: &OperationContext,
    /// # migrator: &sqlx::migrate::Migrator, objects: &ManagedObjectManifest)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// let lease = PgLease::acquire(pool, context).await?;
    /// let applied = context
    ///     .run("schema.apply", |_| lease.migrate_and_apply(migrator, objects))
    ///     .await?;
    /// println!("managed objects {} ({} changed)", applied.digest(), applied.created_or_replaced());
    /// # Ok(()) }
    /// ```
    ///
    /// ```compile_fail,E0599
    /// fn cannot_apply_without_migrating(
    ///     lease: batter_sqlx::PgLease,
    ///     objects: &batter_sqlx::managed::ManagedObjectManifest,
    /// ) {
    ///     let _ = lease.apply(objects);
    /// }
    /// ```
    ///
    /// ```compile_fail,E0382
    /// async fn migrate_then_apply_separately(
    ///     lease: batter_sqlx::PgLease,
    ///     migrator: &sqlx::migrate::Migrator,
    ///     objects: &batter_sqlx::managed::ManagedObjectManifest,
    /// ) {
    ///     let _ = lease.migrate(migrator).await;
    ///     let _ = lease.migrate_and_apply(migrator, objects).await;
    /// }
    /// ```
    pub async fn migrate_and_apply(
        self,
        migrator: &sqlx::migrate::Migrator,
        manifest: &managed::ManagedObjectManifest,
    ) -> Result<managed::AppliedManagedObjects, managed::ManagedApplyError> {
        let operation: SendFuture<'_, _> = Box::pin(managed::migrate_and_apply(
            self,
            migrator,
            manifest,
            async |_, _| Ok(()),
            ConnectionDisposition::ReturnToPool,
            NoTxMigrationPolicy::Reject,
        ));
        operation.await
    }

    /// Commit each pending SQLx migration, then apply the managed manifest and run the
    /// [`PgScopedSql`] callback together in a separate transaction under one ledger advisory
    /// lock, always retiring the connection afterward. Rejects `no_tx` migrations first.
    ///
    /// # Errors
    ///
    /// Committed migrations stay committed on every error or interruption, including a refused
    /// release. [`managed::ManagedApplyWithError::Application`] and `ManagedStateChanged` roll
    /// back managed and callback changes; `Unconfirmed`, `Apply(CommitUnconfirmed)`, and
    /// interruption leave them uncertain.
    ///
    /// ```no_run
    /// use batter_sqlx::{PgLease, managed::ManagedObjectManifest};
    /// # async fn setup(pool: &sqlx::PgPool, ctx: &batter_core::operation::OperationContext,
    /// # migrator: &sqlx::migrate::Migrator, objects: &ManagedObjectManifest)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// let lease = PgLease::acquire(pool, ctx).await?;
    /// let applied = ctx.run("schema.apply", |_| lease.migrate_and_apply_with(
    ///     migrator, objects, async |sql| {
    ///         sqlx::query("GRANT EXECUTE ON FUNCTION app.private_total() TO report_owner")
    ///             .execute(sql.executor()).await?;
    ///         Ok::<_, sqlx::Error>(())
    ///     },
    /// )).await?;
    /// println!("installed {}", applied.digest());
    /// # Ok(()) }
    /// ```
    pub async fn migrate_and_apply_with<E>(
        self,
        migrator: &sqlx::migrate::Migrator,
        manifest: &managed::ManagedObjectManifest,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<(), E>,
    ) -> Result<managed::AppliedManagedObjects, managed::ManagedApplyWithError<E>> {
        Box::pin(managed::application::migrate_and_apply_with(
            self,
            migrator,
            manifest,
            work,
            NoTxMigrationPolicy::Reject,
        ))
        .await
    }

    fn return_to_pool(mut self, _ready: PoolReturnReady) {
        drop(self.connection.take());
    }
}

impl Drop for PgLease {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            drop(connection.detach());
        }
    }
}

impl std::fmt::Debug for PgLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PgLease")
    }
}

/// Run `SELECT 1` under the total budget to check connectivity; errors retire the lease,
/// and success does not verify schema or migration readiness.
pub async fn probe(
    pool: &PgPool,
    context: &OperationContext,
) -> Result<(), OperationError<SqlxFailure>> {
    context
        .run("postgres.probe", |_| async {
            let connection = pool.acquire().await.map_err(SqlxFailure::from)?;
            let lease = PgLease {
                connection: Some(connection),
            };
            lease
                .with_connection(async |session| {
                    sqlx::query("SELECT 1")
                        .execute(session.executor())
                        .await
                        .map(|_| ())
                        .map_err(SqlxFailure::from)
                })
                .await
        })
        .await
}

/// Construct a lazy [`PgProfiledPool`] with library-owned session hooks and register its
/// close finalizer in `slot`. Validates positive capacity, requires a live Tokio runtime,
/// and proves neither connectivity nor remote server-session termination.
///
/// ```no_run
/// use batter_core::cleanup::{CleanupBudget, CleanupStack};
/// use batter_sqlx::{PgSessionProfile, PgSessionTimeouts, pool_in};
/// use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
/// use std::time::Duration;
/// # async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// let mut cleanup = CleanupStack::new();
/// let timeouts = PgSessionTimeouts::new(
///     Duration::from_secs(30),
///     Duration::from_secs(5),
///     Duration::from_secs(10),
///     Duration::from_secs(60),
/// )?;
/// // service_login needs permission to SET ROLE app.
/// let opts = PgConnectOptions::new().username("service_login");
/// let profile =
///     PgSessionProfile::for_connect_options(&opts, "app", vec!["public".into()], timeouts)?
///         .with_application_name("records-service")?;
/// let database = pool_in(cleanup.reserve("postgres.pool")?,
///     PgPoolOptions::new(), opts, profile)?;
/// // Probe database.pool() before readiness. Stop dependents before cleanup.
/// let second = Duration::from_secs(1);
/// let report = cleanup.close(CleanupBudget::new(second, second, second)?).await;
/// assert!(report.is_success());
/// assert!(database.pool().is_closed());
/// # Ok(()) }
/// ```
pub fn pool_in(
    slot: CleanupSlot<'_>,
    pool_options: PgPoolOptions,
    connect_options: PgConnectOptions,
    profile: PgSessionProfile,
) -> Result<PgProfiledPool, sqlx::Error> {
    let database = PgProfiledPool::connect_lazy(connect_options, profile, pool_options)?;
    let closing = database.pool().clone();
    slot.register(move || async move {
        closing.close().await;
        Ok(())
    });
    Ok(database)
}

#[cfg(feature = "test-support")]
pub mod test_support;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CompletionStatus {
    Succeeded,
    Failed,
}
