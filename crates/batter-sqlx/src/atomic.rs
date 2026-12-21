mod bounded;
mod commit;
pub use bounded::PgOperationError;
pub use commit::PgCommitError;
mod error;
pub(crate) mod fast;
pub(crate) mod scope;

pub use error::{CommitUnconfirmed, PgScopeError, PgScopeFailure, PgScopeLoss, PgTransactionError};
pub use scope::PgScopedSql;
use scope::{ScopeSavepoint, command, normalize};

use crate::PgLease;
use sqlx::PgPool;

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
    profile: Option<crate::PgSessionProfile>,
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

    async fn birth(
        pool: &PgPool,
        profile: Option<&crate::PgSessionProfile>,
    ) -> Result<Self, PgTransactionError> {
        let mut lease = PgLease {
            connection: Some(pool.acquire().await?),
        };
        normalize(lease.connection_mut()).await?;
        if let Some(profile) = profile {
            profile.apply(lease.connection_mut()).await?;
        }
        Self::begin_on_lease(lease, profile).await
    }

    async fn birth_profiled_pool(
        database: &crate::PgProfiledPool,
    ) -> Result<Self, PgTransactionError> {
        // PgProfiledPool owns after_connect, before_acquire, and after_release, so
        // every checked-out session is already reset, profiled, and verified.
        let lease = PgLease {
            connection: Some(database.pool().acquire().await?),
        };
        let mut transaction = Self::begin_on_lease(lease, Some(database.profile())).await?;
        transaction.release_pool = Some(database.pool().clone());
        Ok(transaction)
    }

    async fn begin_on_lease(
        mut lease: PgLease,
        profile: Option<&crate::PgSessionProfile>,
    ) -> Result<Self, PgTransactionError> {
        command(
            lease.connection_mut(),
            "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE",
        )
        .await?;
        let xid = sqlx::query_scalar("SELECT pg_catalog.pg_current_xact_id()::text")
            .fetch_one(lease.connection_mut())
            .await?;
        Ok(Self {
            lease,
            xid,
            profile: profile.cloned(),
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
        // this owner is idle; keep its opening check before invoking work.
        if self.profile.is_some() {
            self.validate().await?;
        }
        let savepoint = ScopeSavepoint::begin(self.lease.connection_mut()).await?;
        let result = work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await;
        match result {
            Ok(value) => {
                self.validate().await?;
                // RELEASE merges subtransactions without changing the checked
                // top-level XID, role or GUCs. Its acknowledgement still matters:
                // failure or cancellation must not return a reusable owner.
                savepoint.release(self.lease.connection_mut()).await?;
                Ok((self, Ok(value)))
            }
            Err(application) => {
                // An aborted subtransaction cannot execute the validation SELECT
                // until rollback. A missing guard cannot yield a reusable owner.
                let recovery = async {
                    savepoint.rollback(self.lease.connection_mut()).await?;
                    self.validate().await
                }
                .await;
                match recovery {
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
            self.profile.as_ref(),
        )
        .await
    }
}
