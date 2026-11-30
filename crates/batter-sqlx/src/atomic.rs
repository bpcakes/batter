mod continuity;
mod error;
pub(crate) mod fast;
pub(crate) mod scope;

use continuity::Unconfirmed;
pub(crate) use continuity::{ChangeEvidence, Classified, Lost, Poison};
pub use error::{
    CommitNotSubmitted, CommitUnconfirmed, PgCommitError, PgScopeError, PgScopeFailure,
    PgScopeLoss, PgTransactionError,
};
pub use scope::PgScopedSql;
use scope::{ScopeSavepoint, command, normalize};

use crate::PgLease;
use sqlx::PgPool;

/// Low-level READ COMMITTED, READ WRITE PostgreSQL transaction owner.
/// Prefer [`crate::run_atomic`], which withholds outputs until completion.
///
/// Every SQL scope consumes the owner. Cancellation, panic, boundary loss and
/// all completion paths retire the physical connection; retirement does not
/// confirm server rollback. Acquisition resets session state before BEGIN. The
/// top-level XID is assigned at birth and checked after every scope and before
/// completion. Use PostgreSQL 18 or later.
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

    // Every atomic runner starts here. Birth is not generic, so erasing it once
    // keeps SQLx acquisition, reset and BEGIN out of the runners' futures, which
    // are laid out and proven `Send` in the consumer's crate.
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
        let xid = sqlx::query_scalar("SELECT pg_catalog.pg_current_xact_id()::text")
            .fetch_one(lease.connection_mut())
            .await?;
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
    ///
    /// `Ok((owner, Err(error)))` means savepoint rollback and revalidation both
    /// succeeded, so none of this operation's transactional writes remain.
    /// Nontransactional effects such as sequence increments are not reversed.
    /// Terminal errors preserve the primary error when recovery also fails.
    /// Cancellation never returns an owner, including during savepoint cleanup.
    ///
    /// When validation or savepoint recovery fails natively after the work ran,
    /// the owner first probes the same session before it is retired: one
    /// continuity `SELECT`; if that fails, `ROLLBACK TO SAVEPOINT` on its own
    /// savepoint and a second `SELECT`, or a `ROLLBACK` when the savepoint is
    /// gone. None of these can commit. The canonical runners use the result to
    /// classify the loss; this method returns the original failure unchanged.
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
        self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), PgScopeFailure<E>> {
        self.scoped(work).await.map_err(|lost| lost.failure)
    }

    // `operation`, keeping the evidence that classifies a loss at completion.
    pub(crate) async fn scoped<T, E>(
        mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), Lost<E>> {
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
        let unconfirmed = Unconfirmed::new(self, &savepoint);
        match result {
            Ok(value) => {
                let mut owner = unconfirmed.confirm().await.map_err(Lost::transaction)?;
                // RELEASE merges subtransactions without changing the checked
                // top-level XID, role or GUCs. Its acknowledgement still matters:
                // failure or cancellation must not return a reusable owner.
                savepoint.release(owner.lease.connection_mut()).await?;
                Ok((owner, Ok(value)))
            }
            Err(application) => {
                // An aborted subtransaction cannot execute the validation SELECT
                // until rollback. A missing savepoint cannot yield an owner.
                let recovered = match unconfirmed.recover().await {
                    // The savepoint identified the original transaction after
                    // the body's last statement: the variant decides from here.
                    Ok(mut owner) => match owner.validate().await {
                        Ok(()) => Ok(owner),
                        Err(cause) => Err(Classified::by_variant(cause)),
                    },
                    Err(probed) => Err(probed),
                };
                match recovered {
                    Ok(owner) => Ok((owner, Err(application))),
                    Err(recovery) => Err(Lost::recovery(application, recovery)),
                }
            }
        }
    }

    /// Validate continuity, then submit COMMIT with no intervening application
    /// code. There is no await after the acknowledged COMMIT before returning
    /// evidence. Dropping this future may lose acknowledgement even if
    /// PostgreSQL commits.
    ///
    /// A failed validation is returned before `COMMIT` is submitted:
    /// [`PgCommitError::NotSubmitted`] for a native failure,
    /// [`PgCommitError::TransactionChanged`] when validation observed that
    /// SQL this owner did not issue changed the transaction. Only a failure
    /// after `COMMIT` was handed to the connection is
    /// [`PgCommitError::Unconfirmed`]. Every outcome retires the session.
    ///
    /// Migration: the error type was [`CommitUnconfirmed`] and is now
    /// [`PgCommitError`]; see its rustdoc for the exhaustive match.
    pub async fn commit(mut self) -> Result<PgCommitConfirmed, PgCommitError> {
        if let Err(cause) = self.validate().await {
            // COMMIT was never submitted; dropping `self` retires the session.
            return Err(PgCommitError::before_submission(cause));
        }
        // From here COMMIT is submitted: SQLx can fail before or after the
        // message reaches the server, so every failure is unconfirmed.
        sqlx::raw_sql("COMMIT")
            .execute(self.lease.connection_mut())
            .await
            .map_err(|error| PgCommitError::Unconfirmed(CommitUnconfirmed(error.into())))?;
        // The lease retires even after acknowledgement: arbitrary SQL may have
        // changed session settings or acquired session advisory locks.
        Ok(PgCommitConfirmed(()))
    }

    /// Validate continuity and acknowledge rollback of this exact transaction.
    pub async fn rollback(mut self) -> Result<PgRollbackConfirmed, PgTransactionError> {
        self.validate().await?;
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
