//! Library-owned atomic PostgreSQL workflows and read-only snapshots.
//! PostgreSQL 18 is the minimum supported server for all adapter paths.
//!
//! [`run_atomic`] releases output only after acknowledged commit, with known
//! rejection separate from [`PgAtomicUncertainty`]. [`PgAtomicError`] also says
//! whether the runner ever submitted `COMMIT`; its rustdoc and
//! [`PgCommitNotSubmitted`]'s state when each outcome applies.
//! [`run_atomic_profiled_rerun_in`] owns the one authorized rerun.
//! [`PgReadOnlySnapshot`] owns
//! coherent read-only inspection. Both retire their session on every path.
//! Choose [`run_atomic_with`] to bind one consumer error type through a required
//! [`PgFailurePolicy`]; its `scope.sql(...)` closures support native SQLx `?`
//! without repeated error-type annotations. [`run_atomic_with_in`] preserves
//! these outcomes within an existing operation budget.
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
//!
//! With SQLx 0.9.1, an inherited `PGHOSTADDR` selects the TCP address even
//! when the URL names a host or the caller sets `PgConnectOptions::host`.
//! Migration: for a direct SQLx application that previously selected the URL
//! host, change `PGHOSTADDR=127.0.0.2 ./service` to `env -u PGHOSTADDR ./service`.
//! A stale address can silently reach another server.
//!
//! With `statement_cache_capacity(0)`, a persistent query in a transaction
//! that first returns a custom type can fail with SQLSTATE `26000`,
//! `unnamed prepared statement does not exist`. On 0.9.1, add
//! `.persistent(false)` to the affected query or enable the statement cache.
//!
//! Exceptional manual ownership is confined to [`low_level`]. The lease/session
//! APIs below are low-level connection disposition, not atomic result evidence.
//!
//! [`PgLease`] retires on drop. [`PgLease::with_connection`] is the only path
//! back to the SQLx pool: after supplied work completes with `Ok`, the boundary
//! synchronizes raw PostgreSQL transaction state with an idle-state handshake
//! ending in `ROLLBACK` and returns only on successful cleanup. It retires when
//! work returns `Err`, cleanup fails, or its future is dropped by a deadline,
//! cancellation or unwinding.
//! Work that must never return its connection uses
//! [`PgLease::with_retiring_connection`], which also
//! consumes the lease. Both methods expose only an opaque [`PgSession`], so safe
//! callers cannot replace the physical connection before disposition. A lease
//! cannot be returned after an interrupted query because no public API can
//! borrow it and later choose a different disposition.
//! Retirement releases local pool capacity, **not** server locks or a confirmed
//! rollback. Detached server sessions can outlive [`PgPool::close`] and exceed
//! the pool's `max_connections`. Applications own remote outcome reconciliation.
//!
//! For the last decision before an irreversible external effect, use
//! [`PgDecisionRead`] with [`PgDecisionQuery`]: one prepared OID-bound
//! statement whose connection is retired for every outcome, with nothing
//! awaited after its result.
//!
//! Migration: `batter-sqlx` no longer enables SQLx's `macros` or `offline`
//! features on its normal dependency graph; enable `sqlx/macros` directly in
//! consumer crates that invoke `sqlx::query!` or `#[derive(sqlx::FromRow)]`.
//!
#![forbid(unsafe_code)]

use crate::managed::ConnectionDisposition;

mod atomic;
mod atomic_context;
mod atomic_policy;
mod atomic_rerun;
mod atomic_runner;
mod decision_read;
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
    CommitNotSubmitted, CommitUnconfirmed, PgCommitConfirmed, PgCommitError, PgRollbackConfirmed,
    PgScopeError, PgScopeFailure, PgScopeLoss, PgScopedSql, PgTransactionError,
};
pub use atomic_context::{run_atomic_in, run_atomic_profiled_in};
pub use atomic_policy::{
    PgFailurePolicy, PgPolicyScope, PgScopeRolledBack, run_atomic_fail_fast_with,
    run_atomic_fail_fast_with_in, run_atomic_profiled_fail_fast_with,
    run_atomic_profiled_fail_fast_with_in, run_atomic_profiled_with, run_atomic_profiled_with_in,
    run_atomic_with, run_atomic_with_in,
};
pub use atomic_rerun::{
    PgAttemptResult, PgRerunAuthorization, PgRerunOutcome, run_atomic_profiled_rerun_in,
};
pub use atomic_runner::{
    PgAtomicError, PgAtomicScope, PgAtomicUncertainty, PgCommitNotSubmitted, run_atomic,
    run_atomic_profiled,
};
/// Caller-owned transactions and pools. These entry points require explicit
/// completion/cleanup and are not equivalent to the protected runners or [`pool_in`].
pub mod low_level;
pub use decision_read::{
    PgDecisionBind, PgDecisionColumn, PgDecisionDecode, PgDecisionError, PgDecisionMap,
    PgDecisionQuery, PgDecisionRead, PgDecisionScalar, PgDecisionStage, try_get_unique,
};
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

/// A future erased once at an adapter boundary, as SQLx erases its own pool
/// query futures. Unerased adapter futures would add their whole state and
/// type depth to every enclosing consumer future's size, layout and `Send`
/// proof. Erase at operation boundaries (plus `acquire` below), never at every
/// internal layer.
pub(crate) type SendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// SQLx does not erase `PgPool::acquire`, whose future is large and deeply
/// nested. Futures generic over consumer types are laid out in the consumer's
/// crate, so they acquire through this erasure instead.
pub(crate) fn acquire(
    pool: &PgPool,
) -> SendFuture<'static, Result<PoolConnection<Postgres>, sqlx::Error>> {
    Box::pin(pool.acquire())
}

/// One checked-out connection, retired unless [`Self::with_connection`] proves pool return ready.
///
/// Keep this owner **inside** the operation future so timeout, caller drop and
/// unwinding destroy it. A lease kept outside a cancelled future remains owned
/// until its caller drops it. Disposition follows the outcome of the work run
/// through [`Self::with_connection`]. [`Self::with_retiring_connection`]
/// consumes the same owner without any pool-return transition. There is no
/// asynchronous Drop, transaction manager, Batter-initiated replay, or
/// protection from process death. SQLx 0.9.1 itself sends a statement again,
/// outside a server transaction, when its first response is SQLSTATE `26000` or
/// a stale cached-plan `0A000`; a statement that already caused a
/// non-transactional effect, such as `nextval`, can repeat it. Batter cannot
/// disable that upstream replay.
///
/// Pool return cannot be requested directly:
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
    /// Acquire under the existing total deadline and cancellation lineage.
    ///
    /// Never-polled or already-interrupted calls do not acquire. SQLx owns
    /// cancellation while acquisition is pending; this lease begins only when
    /// acquisition yields a connection. SQLx may discard a connection during
    /// acquisition; no server-session bound is implied at that boundary either.
    /// The bounded acquisition is heap-allocated once, on first poll, so the
    /// returned future stays small and shallow inside consumer handlers.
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

    /// Run work on a connection that is retired for every outcome.
    ///
    /// This consumes the lease and exposes an opaque SQL execution session only
    /// within the supplied future. Completion, error, cancellation, deadline and
    /// unwinding all retire it, so later pool return is unrepresentable. Use
    /// this for deliberately interrupted native operations and for protocols
    /// whose failure leaves remote session state uncertain.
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
    /// The old borrow-then-decide transition is intentionally absent:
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

    /// Run one unit of work on this connection and let its outcome decide disposition.
    ///
    /// `Ok` attempts to synchronize the exact physical connection to an idle
    /// PostgreSQL transaction state before returning it to the SQLx pool;
    /// `Err` retires it. Dropping the returned future before completion,
    /// including during that synchronization or at a deadline or
    /// cancellation boundary, also retires it, so an interrupted query cannot
    /// be followed by pool return. Await it inside the bounding operation so
    /// that boundary owns the drop. SQLx asynchronously checks a returned
    /// connection before reuse and may discard it. This is low-level session
    /// work, not a transaction workflow: use [`run_atomic`] to withhold outputs
    /// until acknowledged disposition. Because the executor can run raw `BEGIN`,
    /// successful work also runs a `BEGIN`/`ROLLBACK` normalization handshake
    /// before pool return. Only the final successful rollback authorizes return;
    /// a cleanup statement that returns failure preserves the application `Ok`
    /// but retires its connection. Dropping this future during cleanup cannot
    /// return the application value; it retires the connection. Applications
    /// whose disposition becomes durable before cleanup must retain that known
    /// outcome outside the cancellable future. The handshake proves an idle
    /// transaction boundary, not a reset of arbitrary session settings,
    /// advisory locks, or prepared transactions.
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

    // Share the consuming disposition path with native query helpers. They retain
    // the query result before this potentially cancellable cleanup begins.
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
        // Failed work/cleanup, or cancellation before proof, retires on drop.
    }

    /// Apply an application-selected native SQLx migration bundle on this lease.
    ///
    /// The lease is consumed and the physical connection remains private. Native
    /// SQLx owns migration selection, locking, history and checksum validation;
    /// this adapter owns only connection disposition. Failure or cancellation
    /// retires the connection, including migration errors that leave a native
    /// session advisory lock held. Success follows the normal idle-state proof
    /// before pool return. Await inside the caller's operation budget.
    ///
    /// The original `MigrateError` is retained as `sqlx::Error::Migrate` inside
    /// the redacted [`SqlxFailure`]. Batter adds no replay or provisioning
    /// policy. Because SQLx 0.9.1 executes `no_tx` migrations outside a
    /// transaction where the driver can itself send a statement again after a
    /// first-response `26000` or stale-plan `0A000`, this protected path rejects
    /// `no_tx` forward migrations before sending SQL with
    /// [`NonTransactionalMigration`] inside `sqlx::Error::Configuration`.
    ///
    /// Migration: `PgLease::migrate` now refuses `no_tx` forward migrations;
    /// callers that explicitly authorize SQLx 0.9.1's non-transactional driver
    /// resend must use [`low_level::migrate_allowing_no_tx_replay`].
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

    /// Run an application-selected SQLx migrator, then apply a managed object
    /// manifest, on this one connection.
    ///
    /// This and [`Self::migrate_and_apply_with`], which also runs application
    /// SQL in the apply transaction, are the only ways to apply a
    /// [`managed::ManagedObjectManifest`], so
    /// managed routines, triggers and constraint triggers always follow the
    /// versioned migrations on the same session: SQL-language bodies are validated against the migrated
    /// catalog, never before it. A session advisory lock keyed by the ledger
    /// spans both phases, so concurrent appliers of one ledger serialize and
    /// one's apply cannot land between another's migrations and objects.
    /// Native SQLx keeps migration selection, locking, history and checksums.
    ///
    /// Apply then runs one transaction, pinned to READ COMMITTED whatever the
    /// session default, so each statement reads what committed before it. It
    /// creates the ledger when absent, locks it `ACCESS EXCLUSIVE` and refuses
    /// any other relation of that name.
    /// It drops each retired object that still exists as the retired kind
    /// (triggers of both kinds first, never `CASCADE`), executes each entry's
    /// source (routines before triggers) unless its ledger row and live
    /// rendered definition show it is already installed, requires each executed
    /// statement to have written exactly its declared identity and kind,
    /// applies the [`managed::PublicExecute`] policy and confirms `PUBLIC` no
    /// longer holds `EXECUTE`, and rewrites the ledger: undeclared rows are
    /// deleted, executed entries record their source checksum,
    /// rendered-definition hash and `applied_at`, and a `manifest` row records
    /// the set digest. Library statements run under fixed canonical session
    /// settings; each source runs under the session's own. PostgreSQL cannot
    /// replace a constraint trigger in place, so an executed constraint
    /// trigger first drops the trigger holding its name, as does a plain
    /// trigger whose name a constraint trigger holds; the drop holds
    /// `ACCESS EXCLUSIVE` on the table until commit, so the re-created trigger
    /// and the routine body it binds become visible together. `DROP TRIGGER`
    /// removes either trigger kind by name, so every trigger drop, retired or
    /// before a create, first takes that lock and reads the trigger again,
    /// acts only on the kind it finds under the lock, and fails with
    /// [`managed::ManagedApplyError::IdentityMismatch`] if the drop reached
    /// another relation than the one apply read. Before any drop, apply takes
    /// every lock its trigger statements need on application tables: each
    /// trigger's table and every partition of a partitioned table's tree,
    /// each with its own `LOCK TABLE ONLY ... NOWAIT` in a savepoint. It
    /// waits for one refused relation at a time while holding none of the
    /// others, so it cannot complete a deadlock whatever order other
    /// transactions lock those relations in. Once it holds the set, it reads
    /// the partition trees again and takes a new set if a partition was
    /// attached or removed meanwhile. After a trigger retirement it reads the
    /// catalog again. Work that this read adds beyond the set, because
    /// another session replaced a managed trigger meanwhile, fails the apply
    /// with [`managed::ManagedApplyError::IdentityMismatch`] before it
    /// requests a lock. Foreign partitions cannot be locked on
    /// their own: a plain row trigger statement on their partitioned table
    /// locks them later, while holding the rest. A session `lock_timeout`
    /// bounds each wait. Each lock needs `MAINTAIN`, `UPDATE`, `DELETE` or
    /// `TRUNCATE` on its relation, partitions included, which the trigger
    /// statements alone do not need; without it apply fails with
    /// [`managed::ManagedApplyError::Statement`] (SQLSTATE `42501`) before
    /// any change, and Batter grants nothing. Every drop precedes the routine
    /// sources and trigger creates. An unchanged,
    /// undrifted set therefore executes no DDL and locks no managed trigger's
    /// table (only the ledger), while a definition changed out of band,
    /// including a disabled trigger, is replaced. Apply never chooses source,
    /// transfers ownership, grants anything, or touches the SQLx ledger.
    ///
    /// The lease is consumed and the connection stays private. Every error,
    /// cancellation or deadline retires it. Any uncommitted transaction and the
    /// session lock end when the server session ends. Success commits,
    /// unlocks and follows the normal idle-state proof before pool return; a
    /// failed unlock after commit still returns the committed result and retires
    /// the connection. Interruption while `COMMIT` is in flight leaves its
    /// outcome unknown; interruption during unlock or pool-return cleanup can
    /// discard the result of an already committed installation. Neither
    /// interruption nor retirement proves rollback or authorizes replay.
    /// Await inside the caller's operation budget. A retired
    /// session still waiting on a lock remains on the server until the lock is
    /// granted. Batter adds no replay or provisioning policy, and rejects
    /// `no_tx` forward migrations before locking or executing SQL with
    /// [`NonTransactionalMigration`] inside [`managed::ManagedApplyError::Migration`].
    ///
    /// Migration: `PgLease::migrate_and_apply` now refuses `no_tx` forward
    /// migrations; callers that explicitly authorize SQLx 0.9.1's
    /// non-transactional driver resend must use
    /// [`low_level::migrate_and_apply_allowing_no_tx_replay`].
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
    /// Objects cannot be applied without the migrator on the same lease; there
    /// is no apply-only method:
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
    /// and a lease consumed by [`Self::migrate`] cannot apply afterwards:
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
    ///
    /// # Errors
    /// Returns [`managed::ManagedApplyError`], retaining native causes behind
    /// redacted diagnostics. Among returned error variants, only
    /// [`managed::ManagedApplyError::CommitUnconfirmed`] leaves the managed
    /// objects' installation uncertain. An interrupted future returns no
    /// `ManagedApplyError` and may also leave installation uncertain, as above.
    /// Read-only verification can inspect the current installed state; it does
    /// not acknowledge termination of a retired session still completing work.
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

    /// Migrate, apply the complete managed set, then run application SQL before
    /// the same transaction commits. Use this when an existing restricted caller
    /// needs ownership or grants on a newly managed private routine.
    ///
    /// The callback receives only [`PgScopedSql`]. Its output is provisional;
    /// errors abort the managed transaction while retaining already committed
    /// migrations. Transaction escape is detected, not undone: explicit `COMMIT`
    /// can publish effects and is reported as unconfirmed, never as rollback.
    /// Managed definitions, ledger contents and the declared PUBLIC execution
    /// policy are checked after the callback. Ownership and exact grants remain
    /// application policy. No automatic retry is authorized by any outcome.
    ///
    /// Bound the entire future with the same operation context used to acquire
    /// this lease. Cancellation retires it; it cannot prove remote rollback or
    /// rule out an in-flight commit. This form retires even after success, since
    /// arbitrary application SQL may change session state. No await follows an
    /// acknowledged commit.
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
    ///
    /// # Errors
    /// [`managed::ManagedApplyWithError`] retains application refusals, native
    /// apply errors and continuity failures separately, with redacted formatting.
    ///
    /// Migration: `PgLease::migrate_and_apply_with` now refuses `no_tx` forward
    /// migrations with [`NonTransactionalMigration`] inside
    /// [`managed::ManagedApplyError::Migration`]; callers that explicitly
    /// authorize SQLx 0.9.1's non-transactional driver resend must use
    /// [`low_level::migrate_and_apply_with_allowing_no_tx_replay`].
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

    /// Native SQLx pool return after acknowledged successful completion.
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

/// Run SELECT 1 with acquisition and query sharing the supplied total budget.
///
/// Success permits native pool reuse. Every unsuccessful acquired lease retires.
/// This performs no creation, migration, schema check, or readiness approval.
/// See the runnable `batter-example-postgres-lifecycle` package for composition.
pub async fn probe(
    pool: &PgPool,
    context: &OperationContext,
) -> Result<(), OperationError<SqlxFailure>> {
    context
        .run("postgres.probe", |_| async {
            // The enclosing boundary already bounds acquisition and query together.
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

/// Construct one lazy profiled pool and register closure before returning it.
///
/// Migration: `pool_in(slot, options, connection)` now also requires `profile`
/// and returns `Result<PgProfiledPool, sqlx::Error>`. Replace
/// `PgProfiledPool::connect`/`PgProfiledPool::connect_lazy` plus manual close
/// registration with this function. Native-hook construction is deliberately
/// confined to [`low_level::pool_in`]. No deprecated shim preserves that gap.
///
/// Configure a direct or session-pooled endpoint as required by [`PgProfiledPool`].
/// The pre-reserved slot cannot reject registration. Positive capacity is
/// validated before SQLx construction; construction and registration never yield.
/// All three session hooks are library-owned; other native pool options remain.
/// Return proves neither connectivity nor schema readiness: probe explicitly.
/// Call within a live Tokio runtime; native construction panics are not converted.
/// The registered finalizer awaits native close after dependent work stops.
/// Clones share both capacity and closure; closing one closes all views. This
/// does not prove remote cancellation or detached server-session termination.
/// If supervision skips cleanup, the finalizer drops its handle without
/// awaiting pool closure. Surviving handles keep the pool live. When the client
/// disconnects, PostgreSQL cleans up open transactions after detecting the
/// disconnect. Client exit sets no deadline for rollback or lock release.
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
/// let profile = PgSessionProfile::new(
///     "service",
///     "service",
///     vec!["public".into()],
///     timeouts,
/// )?;
/// let database = pool_in(cleanup.reserve("postgres.pool")?,
///     PgPoolOptions::new(), PgConnectOptions::new(), profile)?;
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
