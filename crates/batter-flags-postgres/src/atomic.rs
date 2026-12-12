use crate::{
    CommitUncertainty, ErrorClass, PooledStore, StoreError,
    errors::ErrorKind,
    store::bounded,
    write::{RollbackFailure, known_commit_rejection},
};
use batter_sqlx::{PgCommitError, PgDeadlineError, PgScopeFailure, PgScopedSql};
use tokio::time::Instant;

impl crate::ServingStore {
    pub(crate) async fn atomically<T>(
        &self,
        deadline: Instant,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let acquire_deadline = deadline.min(Instant::now() + self.timing.acquire);
        let tx = bounded(acquire_deadline, self.begin(deadline)).await?;
        let (tx, result) = tx
            .operation_until(deadline, async |sql| {
                self.limit_raw(sql, deadline).await?;
                work(sql).await
            })
            .await
            .map_err(scope_error)?;
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                return match bounded(deadline, async {
                    tx.rollback().await.map_err(StoreError::from)
                })
                .await
                {
                    Ok(_) => Err(error),
                    Err(cleanup) => Err(RollbackFailure::both(error, cleanup)),
                };
            }
        };
        match tx
            .commit_until(deadline, std::future::pending())
            .await
            .map_err(CommitFailure::from)
        {
            Ok(_) => Ok(value),
            Err(CommitFailure::Certain(error)) => Err(error),
            Err(CommitFailure::Uncertain(CommitUncertainty::Native(cause))) => {
                Err(StoreError(ErrorKind::Unconfirmed(cause.into_cause())))
            }
            Err(CommitFailure::Uncertain(CommitUncertainty::Deadline)) => {
                Err(StoreError::classified(ErrorClass::CommitUnknown))
            }
        }
    }
}
impl PooledStore {
    pub(crate) async fn limit(
        &self,
        sql: &mut PgScopedSql<'_>,
        deadline: Instant,
    ) -> Result<(), StoreError> {
        let [statement, lock, idle] = self.timing.settings(deadline)?;
        sqlx::query("SELECT set_config('statement_timeout',$1,true), set_config('lock_timeout',$2,true), set_config('idle_in_transaction_session_timeout',$3,true)")
            .bind(statement).bind(lock).bind(idle).execute(sql.executor()).await?;
        Ok(())
    }
}

pub(crate) fn scope_error(
    error: PgDeadlineError<PgScopeFailure<StoreError>, StoreError>,
) -> StoreError {
    match error {
        PgDeadlineError::Elapsed => StoreError::classified(ErrorClass::Deadline),
        PgDeadlineError::Failed(error) => StoreError(ErrorKind::Scope(Box::new(error))),
        PgDeadlineError::RecoveryElapsed(error) => RollbackFailure::deadline(error),
    }
}

pub(crate) enum CommitFailure {
    Certain(StoreError),
    Uncertain(CommitUncertainty),
}

impl From<PgCommitError> for CommitFailure {
    fn from(error: PgCommitError) -> Self {
        match error {
            PgCommitError::Interrupted => {
                Self::Certain(StoreError::classified(ErrorClass::Interrupted))
            }
            PgCommitError::DeadlineBeforeCommit => {
                Self::Certain(StoreError::classified(ErrorClass::Deadline))
            }
            PgCommitError::Validation(cause) => Self::Certain(cause.into()),
            PgCommitError::Unconfirmed(cause) if known_commit_rejection(cause.cause()) => {
                Self::Certain(cause.into_cause().into())
            }
            PgCommitError::Unconfirmed(cause) => Self::Uncertain(CommitUncertainty::Native(cause)),
            PgCommitError::AcknowledgementDeadline => Self::Uncertain(CommitUncertainty::Deadline),
        }
    }
}
