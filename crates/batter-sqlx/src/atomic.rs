mod error;
pub(crate) mod fast;
pub(crate) mod scope;

pub use error::{CommitUnconfirmed, PgScopeError, PgScopeFailure, PgScopeLoss, PgTransactionError};
pub use scope::PgScopedSql;
use scope::{ScopeSavepoint, command, normalize};

use crate::{FailureClass, PgLease, PgSessionProfile};
use futures_util::TryStreamExt;
use sqlx::{
    Either, PgPool, Row,
    postgres::{PgDatabaseError, PgSeverity},
};
use std::{pin::pin, sync::Arc};

const BEGIN_XID_SQL: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE; \
                             SELECT pg_catalog.pg_current_xact_id()::text";

/// Low-level PostgreSQL 18+ `READ COMMITTED`, `READ WRITE` transaction owner.
/// Each SQL scope consumes the owner. Cancellation, panic and boundary loss retire
/// the connection without proving rollback. Prefer [`crate::run_atomic`].
///
/// ```no_run
/// use batter_sqlx::low_level::PgAtomicTransaction;
/// # async fn example(pool: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
/// let tx = PgAtomicTransaction::begin(pool).await?;
/// let (tx, ()) = tx.application(async |sql| {
///     sqlx::query("INSERT INTO audit_events (message) VALUES ('submitted')")
///         .execute(sql.executor()).await?;
///     Ok::<_, sqlx::Error>(())
/// }).await?;
/// let committed = tx.commit().await?;
/// # let _ = committed;
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0382
/// async fn cancelled(tx: batter_sqlx::low_level::PgAtomicTransaction) {
///     let future = tx.application(async |_| Ok::<_, sqlx::Error>(()));
///     drop(future);
///     tx.commit().await.unwrap();
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn extract(mut tx: batter_sqlx::low_level::PgAtomicTransaction) {
///     let _ = tx.executor();
/// }
/// ```
///
/// ```compile_fail,E0451
/// fn forge() {
///     let _ = batter_sqlx::low_level::PgAtomicTransaction { lease: todo!(), xid: String::new() };
/// }
/// ```
#[must_use = "complete the transaction through a consuming operation"]
pub struct PgAtomicTransaction {
    lease: PgLease,
    xid: String,
    profile: Option<Arc<PgSessionProfile>>,
    release_pool: Option<PgPool>,
}

/// Acknowledgement of this owner's COMMIT, not an authorization to replay.
#[derive(Debug)]
#[must_use]
pub struct PgCommitConfirmed(());

/// Acknowledgement of this owner's ROLLBACK.
#[derive(Debug)]
#[must_use]
pub struct PgRollbackConfirmed(());

impl std::fmt::Debug for PgAtomicTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PgAtomicTransaction")
    }
}

impl PgAtomicTransaction {
    /// Acquire and begin a fresh transaction. Bound the entire consuming workflow
    /// with an OperationContext when a deadline/cancellation lineage is required.
    pub async fn begin(pool: &PgPool) -> Result<Self, PgTransactionError> {
        Self::begin_with_profile(pool, None).await
    }

    /// Establish declared session policy after reset and before transaction birth.
    pub async fn begin_profiled(
        pool: &PgPool,
        profile: &crate::PgSessionProfile,
    ) -> Result<Self, PgTransactionError> {
        Self::begin_with_profile(pool, Some(profile)).await
    }

    pub(crate) async fn begin_with_profile(
        pool: &PgPool,
        profile: Option<&crate::PgSessionProfile>,
    ) -> Result<Self, PgTransactionError> {
        let birth: crate::SendFuture<'_, _> = Box::pin(Self::birth(pool, profile));
        birth.await
    }

    pub(crate) async fn begin_profiled_pool(
        database: &crate::PgProfiledPool,
    ) -> Result<Self, PgTransactionError> {
        let birth: crate::SendFuture<'_, _> = Box::pin(Self::birth_profiled_pool(database));
        birth.await
    }

    pub(crate) async fn begin_with_profile_and_guard(
        pool: &PgPool,
        profile: Option<&PgSessionProfile>,
    ) -> Result<(Self, ScopeSavepoint), PgTransactionError> {
        let birth: crate::SendFuture<'_, _> = Box::pin(async move {
            let mut lease = PgLease {
                connection: Some(pool.acquire().await?),
            };
            if let Some(profile) = profile {
                profile
                    .reset_and_apply_retiring_raw(lease.connection_mut())
                    .await?;
            } else {
                normalize(lease.connection_mut()).await?;
            }
            let guard = ScopeSavepoint::fresh();
            let transaction =
                Self::begin_on_lease(lease, profile.cloned().map(Arc::new), Some(guard.name()))
                    .await?;
            Ok((transaction, guard))
        });
        birth.await
    }

    pub(crate) async fn begin_profiled_pool_with_guard(
        database: &crate::PgProfiledPool,
    ) -> Result<(Self, ScopeSavepoint), PgTransactionError> {
        let birth: crate::SendFuture<'_, _> = Box::pin(async move {
            let lease = PgLease {
                connection: Some(database.pool().acquire().await?),
            };
            let guard = ScopeSavepoint::fresh();
            let mut transaction =
                Self::begin_on_lease(lease, Some(database.profile_arc()), Some(guard.name()))
                    .await?;
            transaction.release_pool = Some(database.pool().clone());
            Ok((transaction, guard))
        });
        birth.await
    }

    pub(crate) async fn begin_with_scope(
        database: &crate::PgProfiledPool,
    ) -> Result<(Self, ScopeSavepoint), PgTransactionError> {
        let birth: crate::SendFuture<'_, _> = Box::pin(async move {
            let profile = database.profile_arc();
            let budget = database.pool().options().get_acquire_timeout();
            let deadline = tokio::time::Instant::now().checked_add(budget);
            let timed_out = |_| PgTransactionError::from(sqlx::Error::PoolTimedOut);
            // Only bypass before_acquire when min_connections == 0: in SQLx 0.9.1,
            // retiring a checked-out PoolConnection on min_connections > 0 spawns
            // a 300s maintenance task that pins permits and blocks pool.close().
            if database.pool().options().get_min_connections() == 0
                && let Some(connection) = database.pool().try_acquire()
            {
                let opened = Self::open_with_scope(
                    database,
                    Arc::clone(&profile),
                    connection,
                    database.profile().verify_idle_sql(),
                );
                match timeout_at_optional(deadline, opened).await {
                    Ok(Ok(opened)) => return Ok(opened),
                    Ok(Err(error)) => {
                        if !is_replaceable_idle_error(&error) {
                            return Err(error);
                        }
                        warn_idle_refused(&error);
                    }
                    Err(_) => {
                        let error = PgTransactionError::from(sqlx::Error::PoolTimedOut);
                        warn_idle_refused(&error);
                        return Err(error);
                    }
                }
            }
            let connection = timeout_at_optional(deadline, database.pool().acquire())
                .await
                .map_err(timed_out)??;
            Self::open_with_scope(
                database,
                profile,
                connection,
                database.profile().verify_sql(),
            )
            .await
        });
        birth.await
    }

    async fn open_with_scope(
        database: &crate::PgProfiledPool,
        profile: Arc<PgSessionProfile>,
        connection: sqlx::pool::PoolConnection<sqlx::Postgres>,
        verify_sql: &str,
    ) -> Result<(Self, ScopeSavepoint), PgTransactionError> {
        let mut lease = PgLease {
            connection: Some(connection),
        };
        let savepoint = ScopeSavepoint::fresh();
        let sql = format!(
            "{BEGIN_XID_SQL}; SAVEPOINT {}; {verify_sql}",
            savepoint.name()
        );
        let (begun, verified) = {
            let mut rows = [None, None];
            let mut stream =
                pin!(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).fetch_many(lease.connection_mut()));
            while let Some(item) = stream.try_next().await? {
                if let Either::Right(row) = item {
                    if rows[0].is_none() {
                        rows[0] = Some(row);
                    } else if rows[1].is_none() {
                        rows[1] = Some(row);
                    } else {
                        return Err(sqlx::Error::Protocol(
                            "PostgreSQL transaction opening returned too many rows".into(),
                        )
                        .into());
                    }
                }
            }
            let [Some(begun), Some(verified)] = rows else {
                return Err(sqlx::Error::RowNotFound.into());
            };
            (begun, verified)
        };
        let xid: String = begun.try_get(0)?;
        scope::check_transaction_row(&verified, &xid, Some(&profile))?;
        let transaction = Self {
            lease,
            xid,
            profile: Some(profile),
            release_pool: Some(database.pool().clone()),
        };
        Ok((transaction, savepoint))
    }

    async fn birth(
        pool: &PgPool,
        profile: Option<&crate::PgSessionProfile>,
    ) -> Result<Self, PgTransactionError> {
        let mut lease = PgLease {
            connection: Some(pool.acquire().await?),
        };
        if let Some(profile) = profile {
            profile
                .reset_and_apply_retiring_raw(lease.connection_mut())
                .await?;
        } else {
            normalize(lease.connection_mut()).await?;
        }
        Self::begin_on_lease(lease, profile.cloned().map(Arc::new), None).await
    }

    async fn birth_profiled_pool(
        database: &crate::PgProfiledPool,
    ) -> Result<Self, PgTransactionError> {
        // PgProfiledPool owns after_connect, before_acquire, and after_release, so
        // every checked-out session is already reset, profiled, and verified.
        let lease = PgLease {
            connection: Some(database.pool().acquire().await?),
        };
        let mut transaction =
            Self::begin_on_lease(lease, Some(database.profile_arc()), None).await?;
        transaction.release_pool = Some(database.pool().clone());
        Ok(transaction)
    }

    async fn begin_on_lease(
        mut lease: PgLease,
        profile: Option<Arc<PgSessionProfile>>,
        guard: Option<&str>,
    ) -> Result<Self, PgTransactionError> {
        let sql = match guard {
            Some(name) => format!("{BEGIN_XID_SQL}; SAVEPOINT {name}"),
            None => BEGIN_XID_SQL.to_owned(),
        };
        let row = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .fetch_one(lease.connection_mut())
            .await?;
        let xid: String = row.try_get(0)?;
        Ok(Self {
            lease,
            xid,
            profile,
            release_pool: None,
        })
    }

    /// Run application SQL, consuming the owner on any returned error; outputs remain
    /// provisional until commit. Detects explicit transaction control after execution.
    pub async fn application<T, E>(
        self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, T), PgScopeError<E>> {
        let (owner, result) = self.operation(work).await.map_err(PgScopeError::Terminal)?;
        match result {
            Ok(value) => Ok((owner, value)),
            Err(error) => Err(PgScopeError::Application(error)),
        }
    }

    /// Run a library operation inside its own savepoint. `Ok((owner, Err(_)))` guarantees
    /// savepoint rollback and revalidation succeeded (nontransactional effects remain).
    ///
    /// ```no_run
    /// # async fn example(tx: batter_sqlx::low_level::PgAtomicTransaction) -> Result<(), Box<dyn std::error::Error>> {
    /// let (tx, result) = tx.operation(async |sql| {
    ///     sqlx::query("INSERT INTO audit_events (message) VALUES ('operation')")
    ///         .execute(sql.executor()).await?;
    ///     Ok::<_, sqlx::Error>(())
    /// }).await?;
    /// match result {
    ///     Ok(()) => { let _ = tx.commit().await?; }
    ///     Err(_) => { let _ = tx.rollback().await?; }
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn operation<T, E>(
        mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), PgScopeFailure<E>> {
        // No native connection escapes this owner, and every returning operation
        // already validated session/transaction state. A profile also observes
        // external schema existence/USAGE, which another session can change while
        // this owner is idle; combine the opening check with the savepoint.
        let savepoint = if let Some(profile) = self.profile.as_deref() {
            let scope = ScopeSavepoint::fresh();
            let sql = format!("SAVEPOINT {}; {}", scope.name(), profile.verify_sql());
            scope::validate_and_follow(self.lease.connection_mut(), sql, |row| {
                scope::check_transaction_row(row, &self.xid, Some(profile))
            })
            .await?;
            scope
        } else {
            ScopeSavepoint::begin(self.lease.connection_mut()).await?
        };
        let result = work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await;
        self.close_scope(savepoint, result).await
    }

    // Awaits `work` itself, as `operation` does: another async layer around it
    // can exceed rustc's recursion limit where a consumer proves Send.
    pub(crate) async fn run_opened<T, E>(
        mut self,
        savepoint: ScopeSavepoint,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), PgScopeFailure<E>> {
        let result = work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await;
        self.close_scope(savepoint, result).await
    }

    async fn close_scope<T, E>(
        mut self,
        savepoint: ScopeSavepoint,
        result: Result<T, E>,
    ) -> Result<(Self, Result<T, E>), PgScopeFailure<E>> {
        match result {
            Ok(value) => {
                // Validate before RELEASE so boundary loss is not masked by
                // savepoint errors; draining confirms RELEASE acknowledgement.
                let profile = self.profile.as_deref();
                let sql = format!(
                    "{}; RELEASE SAVEPOINT {}",
                    scope::transaction_validate_sql(profile),
                    savepoint.name()
                );
                scope::validate_and_follow(self.lease.connection_mut(), sql, |row| {
                    scope::check_transaction_row(row, &self.xid, profile)
                })
                .await?;
                Ok((self, Ok(value)))
            }
            Err(application) => {
                // An aborted subtransaction cannot execute the validation SELECT
                // until rollback. A missing guard cannot yield a reusable owner.
                let profile = self.profile.as_deref();
                let sql = format!(
                    "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}; {}",
                    scope::transaction_validate_sql(profile),
                    sp = savepoint.name()
                );
                match scope::validate_and_follow(self.lease.connection_mut(), sql, |row| {
                    scope::check_transaction_row(row, &self.xid, profile)
                })
                .await
                {
                    Ok(()) => Ok((self, Err(application))),
                    Err(recovery) => Err(PgScopeFailure::Recovery {
                        application,
                        recovery: recovery.into(),
                    }),
                }
            }
        }
    }

    /// Commit with no intervening application code after the last validated scope.
    /// There is no await after the acknowledged COMMIT before returning evidence.
    /// Dropping this future may lose acknowledgement even if PostgreSQL commits.
    pub async fn commit(mut self) -> Result<PgCommitConfirmed, CommitUnconfirmed> {
        // Every returning scope already validated continuity and profile state,
        // and no raw connection escapes this owner between that check and COMMIT.
        command(self.lease.connection_mut(), "COMMIT")
            .await
            .map_err(CommitUnconfirmed)?;
        // A caller-supplied pool can have a profile without the release hook.
        // Only PgProfiledPool guarantees reset and verification before idle reuse.
        if let Some(pool) = &self.release_pool
            && let Some(mut connection) = self.lease.connection.take()
        {
            // SQLx's default drop task can hold a permit forever on a stalled
            // reset or ping. Dropping its return future also drops the socket
            // and permit. Never await cleanup after commit acknowledgement.
            let budget = pool.options().get_acquire_timeout();
            tokio::spawn(tokio::time::timeout(budget, connection.return_to_pool()));
        }
        Ok(PgCommitConfirmed(()))
    }

    /// Acknowledge rollback of this validated transaction.
    pub async fn rollback(mut self) -> Result<PgRollbackConfirmed, PgTransactionError> {
        command(self.lease.connection_mut(), "ROLLBACK").await?;
        Ok(PgRollbackConfirmed(()))
    }

    async fn validate(&mut self) -> Result<(), PgTransactionError> {
        scope::validate_transaction(
            self.lease.connection_mut(),
            &self.xid,
            self.profile.as_deref(),
        )
        .await
    }
}

async fn timeout_at_optional<F: std::future::Future>(
    deadline: Option<tokio::time::Instant>,
    future: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future).await,
        None => Ok(future.await),
    }
}

fn is_replaceable_idle_error(error: &PgTransactionError) -> bool {
    match error {
        PgTransactionError::TransactionBoundaryLost
        | PgTransactionError::TransactionIsolationChanged
        | PgTransactionError::TransactionAccessChanged => true,
        PgTransactionError::Query(failure) => {
            if failure.class() == FailureClass::Transport
                || matches!(
                    failure.native(),
                    sqlx::Error::Configuration(_) | sqlx::Error::RowNotFound
                )
            {
                return true;
            }
            failure.native().as_database_error().is_some_and(|db| {
                db.try_downcast_ref::<PgDatabaseError>().is_some_and(|pg| {
                    matches!(pg.severity(), PgSeverity::Fatal | PgSeverity::Panic)
                }) || db.code().is_some_and(|code| {
                    code.starts_with("08")
                        || code.starts_with("57P")
                        || matches!(code.as_ref(), "42501" | "42704" | "22023" | "25P02")
                })
            })
        }
    }
}

fn warn_idle_refused(error: &PgTransactionError) {
    let (class, cause): (FailureClass, &dyn std::error::Error) = match error {
        PgTransactionError::Query(failure) => (failure.class(), failure),
        _ => (FailureClass::Other, error),
    };
    tracing::warn!(target: "batter_sqlx::pool", ?class, error = %cause, "idle PostgreSQL session refused");
}
