use super::{PgAtomicTransaction, PgScopeFailure, PgScopedSql, scope::ScopeSavepoint};
use crate::{PgDeadlineError, deadline::until};
use std::{convert::Infallible, error::Error, fmt, future::pending, pin::pin};
use tokio::time::Instant;

/// An interruptible savepoint operation retired its owner. An interruption
/// during recovery retains both the application rejection and the signal.
/// See [`PgAtomicTransaction::operation_until_or_interrupt`].
///
/// ```
/// use batter_sqlx::PgOperationError;
/// let error = PgOperationError::RecoveryInterrupted {
///     application: "rejection", interrupt: "shutdown",
/// };
/// assert_eq!(error.to_string(), "PostgreSQL recovery interrupted after rejection");
/// ```
pub enum PgOperationError<E, I = ()> {
    /// An interrupt arrived before the operation returned a rejection.
    Interrupted(I),
    /// The operation rejected and an interrupt stopped savepoint recovery.
    RecoveryInterrupted {
        /// Original application rejection.
        application: E,
        /// The interrupt future's output.
        interrupt: I,
    },
    /// Deadline or scope failure, as in [`PgAtomicTransaction::operation_until`].
    Failed(PgDeadlineError<PgScopeFailure<E>, E>),
}

impl<E, I> fmt::Display for PgOperationError<E, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interrupted(_) => f.write_str("PostgreSQL operation interrupted"),
            Self::RecoveryInterrupted { .. } => {
                f.write_str("PostgreSQL recovery interrupted after rejection")
            }
            Self::Failed(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl<E, I> fmt::Debug for PgOperationError<E, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<E: Error + 'static, I> Error for PgOperationError<E, I> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Interrupted(_) => None,
            Self::RecoveryInterrupted { application, .. } => Some(application),
            Self::Failed(error) => Some(error),
        }
    }
}

enum SavepointOutcome<T, E> {
    Released(T),
    Rejected(ScopeSavepoint, E),
}

impl PgAtomicTransaction {
    /// Runs a savepoint operation and recovery under one deadline, retaining an observed
    /// rejection if recovery times out. Expiry retires the owner. Dropping the outer future can
    /// still lose the result.
    ///
    /// ```no_run
    /// # async fn example(pool: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
    /// let tx = batter_sqlx::low_level::PgAtomicTransaction::begin(pool).await?;
    /// let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    /// let (tx, result) = tx.operation_until(deadline, async |sql| {
    ///     sqlx::query("INSERT INTO audit_events DEFAULT VALUES")
    ///         .execute(sql.executor()).await
    /// }).await?;
    /// match result {
    ///     Ok(_) => { let _ = tx.commit().await?; }
    ///     Err(_) => { let _ = tx.rollback().await?; }
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn operation_until<T, E>(
        self,
        deadline: Instant,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), PgDeadlineError<PgScopeFailure<E>, E>> {
        self.operation_until_or_interrupt(deadline, pending::<Infallible>(), work)
            .await
            .map_err(|error| match error {
                PgOperationError::Failed(error) => error,
                PgOperationError::Interrupted(never)
                | PgOperationError::RecoveryInterrupted {
                    interrupt: never, ..
                } => match never {},
            })
    }

    /// Like [`Self::operation_until`]. Any completion of `interrupt`, including
    /// a closed channel's error, retires the owner without confirming rollback.
    /// Await this method to retain a rejection observed before interruption.
    ///
    /// ```no_run
    /// # fn record<T>(_: T) {}
    /// # async fn example(tx: batter_sqlx::low_level::PgAtomicTransaction, deadline: tokio::time::Instant, stop: impl Future<Output = ()>) {
    /// let attempt = tx.operation_until_or_interrupt(deadline, stop, async |sql| {
    ///     sqlx::query("INSERT INTO audit_events DEFAULT VALUES").execute(sql.executor()).await
    /// }).await;
    /// match attempt {
    ///     Ok((tx, Ok(_))) => record(tx.commit_until(deadline, std::future::pending()).await),
    ///     Ok((tx, Err(error))) => record((error, tx.rollback().await)),
    ///     Err(failure) => record(failure),
    /// }
    /// # }
    /// ```
    pub async fn operation_until_or_interrupt<T, E, I>(
        mut self,
        deadline: Instant,
        interrupt: impl Future<Output = I>,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<(Self, Result<T, E>), PgOperationError<E, I>> {
        let mut interrupt = pin!(interrupt);
        let outcome = tokio::select! {
            biased;
            signal = &mut interrupt => return Err(PgOperationError::Interrupted(signal)),
            result = self.run_savepoint(deadline, work) => result.map_err(PgOperationError::Failed)?,
        };
        let (guard, application) = match outcome {
            SavepointOutcome::Released(value) => return Ok((self, Ok(value))),
            SavepointOutcome::Rejected(guard, application) => (guard, application),
        };
        // Keep the rejection outside both the interrupted and timed recovery futures.
        let recovery = tokio::select! {
            biased;
            signal = interrupt => return Err(PgOperationError::RecoveryInterrupted {
                application,
                interrupt: signal,
            }),
            recovered = until(deadline, async {
                guard.rollback(self.lease.connection_mut()).await?;
                self.validate().await
            }) => recovered,
        };
        match recovery {
            Ok(Ok(())) => Ok((self, Err(application))),
            Ok(Err(recovery)) => Err(PgOperationError::Failed(PgDeadlineError::Failed(
                PgScopeFailure::Recovery {
                    application,
                    recovery: recovery.into(),
                },
            ))),
            Err(_) => Err(PgOperationError::Failed(PgDeadlineError::RecoveryElapsed(
                application,
            ))),
        }
    }

    async fn run_savepoint<T, E>(
        &mut self,
        deadline: Instant,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<SavepointOutcome<T, E>, PgDeadlineError<PgScopeFailure<E>, E>> {
        let guard = until(deadline, async {
            if self.profile.is_some() {
                self.validate().await?;
            }
            ScopeSavepoint::begin(self.lease.connection_mut()).await
        })
        .await
        .map_err(|_| PgDeadlineError::Elapsed)?
        .map_err(|e| PgDeadlineError::Failed(e.into()))?;
        let result = until(
            deadline,
            work(&mut PgScopedSql {
                connection: self.lease.connection_mut(),
            }),
        )
        .await
        .map_err(|_| PgDeadlineError::Elapsed)?;
        match result {
            Ok(value) => {
                until(deadline, async {
                    self.validate().await?;
                    guard.release(self.lease.connection_mut()).await
                })
                .await
                .map_err(|_| PgDeadlineError::Elapsed)?
                .map_err(|e| PgDeadlineError::Failed(e.into()))?;
                Ok(SavepointOutcome::Released(value))
            }
            Err(application) => Ok(SavepointOutcome::Rejected(guard, application)),
        }
    }
}
