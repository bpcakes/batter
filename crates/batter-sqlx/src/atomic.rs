mod continuity;
mod error;
pub(crate) mod fast;
pub(crate) mod scope;

#[cfg(test)]
pub(crate) use continuity::Classified;
use continuity::Unconfirmed;
pub(crate) use continuity::{ChangeEvidence, Lost, Poison};
pub use error::{
    CommitNotSubmitted, CommitUnconfirmed, PgCommitError, PgScopeError, PgScopeFailure,
    PgScopeLoss, PgTransactionError,
};
pub use scope::PgScopedSql;
use scope::{ScopeSavepoint, command, normalize};

use crate::PgLease;
use sqlx::{PgPool, Row};

/// Low-level READ COMMITTED, READ WRITE PostgreSQL transaction owner.
/// Prefer [`crate::run_atomic`], which withholds outputs until completion.
///
/// Every SQL scope consumes the owner. Cancellation, panic, boundary loss and
/// all completion paths retire the physical connection; retirement does not
/// confirm server rollback. Acquisition resets session state before BEGIN. The
/// top-level XID is assigned at birth and read again after every scope's SQL,
/// before `ROLLBACK`, and, without a declared profile, before `COMMIT`. A
/// declared profile is checked before every scope's work and before `COMMIT`.
/// Use PostgreSQL 18 or later.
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
/// Cancellation cannot hand the same owner back to its caller:
/// ```compile_fail,E0382
/// async fn cancelled(tx: batter_sqlx::low_level::PgAtomicTransaction) {
///     let future = tx.application(async |_| Ok::<_, sqlx::Error>(()));
///     drop(future);
///     tx.commit().await.unwrap();
/// }
/// ```
/// ```compile_fail,E0599
/// fn extract(mut tx: batter_sqlx::low_level::PgAtomicTransaction) {
///     let _ = tx.executor();
/// }
/// ```
/// ```compile_fail,E0451
/// fn forge() {
///     let _ = batter_sqlx::low_level::PgAtomicTransaction {
///         lease: todo!(),
///         xid: String::new(),
///         profile: None,
///     };
/// }
/// ```
#[must_use = "complete the transaction through a consuming operation"]
pub struct PgAtomicTransaction {
    lease: PgLease,
    xid: String,
    profile: Option<crate::PgSessionProfile>,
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
        command(
            lease.connection_mut(),
            "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE",
        )
        .await?;
        // Simple-query + pg_catalog-qualified to match every later continuity read.
        let xid = sqlx::raw_sql("SELECT pg_catalog.pg_current_xact_id()::pg_catalog.text")
            .fetch_one(lease.connection_mut())
            .await?
            .try_get(0)?;
        Ok(Self {
            lease,
            xid,
            profile: profile.cloned(),
        })
    }

    /// Run application SQL. Any returned application error consumes the owner.
    /// Application savepoints are confined to this scope. Explicit transaction
    /// control is detected after execution; already committed effects cannot be
    /// undone. Values returned from SQL remain provisional until commit.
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

    /// Run a composable library operation inside its own savepoint.
    /// `Ok((owner, Err(error)))` confirms savepoint rollback and revalidation;
    /// terminal failures retire the session immediately without continuity
    /// probing (which runs only in canonical runners).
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
        self.check_profile().await?;
        let savepoint = ScopeSavepoint::begin(self.lease.connection_mut()).await?;
        let result = work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await;
        match result {
            Ok(value) => {
                self.validate().await?;
                savepoint.release(self.lease.connection_mut()).await?;
                Ok((self, Ok(value)))
            }
            // An aborted subtransaction rejects SELECT until rolled back to savepoint.
            Err(application) => {
                let recovery = async {
                    savepoint.rewind(self.lease.connection_mut()).await?;
                    savepoint.release(self.lease.connection_mut()).await?;
                    self.validate().await
                }
                .await;
                match recovery {
                    Ok(()) => Ok((self, Err(application))),
                    Err(recovery) => Err(PgScopeFailure::Recovery {
                        application,
                        recovery: std::sync::Arc::new(recovery),
                    }),
                }
            }
        }
    }

    pub(crate) async fn scoped<T, E>(
        mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), Lost<E>> {
        // Profile runs before work (never after body SQL) to catch prior-scope drift and external revocations.
        self.check_profile().await?;
        let savepoint = ScopeSavepoint::begin(self.lease.connection_mut()).await?;
        let result = work(&mut PgScopedSql {
            connection: self.lease.connection_mut(),
        })
        .await;
        let unconfirmed = Unconfirmed::new(self, &savepoint);
        match result {
            Ok(value) => {
                let owner = unconfirmed.settle().await.map_err(Lost::transaction)?;
                Ok((owner, Ok(value)))
            }
            Err(application) => match unconfirmed.recover().await {
                Ok(owner) => Ok((owner, Err(application))),
                Err(recovery) => Err(Lost::recovery(application, recovery)),
            },
        }
    }

    /// Check the profile (or continuity when unprofiled), then submit `COMMIT`
    /// with no await after acknowledgement; dropping may lose acknowledgement.
    /// Migration: returns [`PgCommitError`] instead of [`CommitUnconfirmed`].
    pub async fn commit(mut self) -> Result<PgCommitConfirmed, PgCommitError> {
        if let Err(cause) = self.check_before_commit().await {
            return Err(PgCommitError::before_submission(cause));
        }
        sqlx::raw_sql("COMMIT")
            .execute(self.lease.connection_mut())
            .await
            .map_err(|error| PgCommitError::Unconfirmed(CommitUnconfirmed(error.into())))?;
        // Always retire even after acknowledged COMMIT: body SQL may have changed session state or advisory locks.
        Ok(PgCommitConfirmed(()))
    }

    /// Validate continuity and acknowledge rollback of this exact transaction.
    pub async fn rollback(mut self) -> Result<PgRollbackConfirmed, PgTransactionError> {
        self.validate().await?;
        command(self.lease.connection_mut(), "ROLLBACK").await?;
        Ok(PgRollbackConfirmed(()))
    }

    async fn validate(&mut self) -> Result<(), PgTransactionError> {
        scope::validate_transaction(self.lease.connection_mut(), &self.xid).await
    }

    async fn check_profile(&mut self) -> Result<(), PgTransactionError> {
        match &self.profile {
            None => Ok(()),
            Some(profile) => Ok(profile.verify(self.lease.connection_mut()).await?),
        }
    }

    async fn check_before_commit(&mut self) -> Result<(), PgTransactionError> {
        match self.profile {
            Some(_) => self.check_profile().await,
            None => self.validate().await,
        }
    }
}
