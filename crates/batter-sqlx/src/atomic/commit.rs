use super::{CommitUnconfirmed, PgAtomicTransaction, PgCommitConfirmed, PgTransactionError};
use crate::deadline::until;
use std::{error::Error, fmt};
use tokio::time::Instant;

/// Interruption, validation failure and expiry before submission retire the connection without
/// sending COMMIT. [`AcknowledgementDeadline`](Self::AcknowledgementDeadline) and
/// [`Unconfirmed`](Self::Unconfirmed) leave the outcome unknown and never authorize replay.
pub enum PgCommitError {
    /// The interrupt completed before submission.
    Interrupted,
    /// The deadline elapsed before submission.
    DeadlineBeforeCommit,
    /// The continuity check failed before submission.
    Validation(PgTransactionError),
    /// COMMIT was submitted and its acknowledgement deadline elapsed.
    AcknowledgementDeadline,
    /// The submitted COMMIT returned a native failure.
    Unconfirmed(CommitUnconfirmed),
}

impl fmt::Display for PgCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Interrupted => "interrupted before COMMIT",
            Self::DeadlineBeforeCommit => "deadline elapsed before COMMIT",
            Self::Validation(_) => "transaction validation failed before COMMIT",
            Self::AcknowledgementDeadline => "COMMIT acknowledgement deadline elapsed",
            Self::Unconfirmed(_) => "COMMIT was not confirmed",
        })
    }
}
impl fmt::Debug for PgCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl Error for PgCommitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(e) => Some(e),
            Self::Unconfirmed(e) => Some(e),
            _ => None,
        }
    }
}

impl PgAtomicTransaction {
    /// Interrupts can stop validation. After submission, only the native result or deadline
    /// ends the wait. Dropping the future can lose acknowledgement.
    /// Migration: replace `commit_unless(interrupt)` with `commit_until(deadline, interrupt)`.
    ///
    /// ```no_run
    /// # async fn example(tx: batter_sqlx::low_level::PgAtomicTransaction, deadline: tokio::time::Instant) -> Result<(), batter_sqlx::PgCommitError> {
    /// let _confirmed = tx.commit_until(deadline, std::future::pending()).await?;
    /// # Ok(()) }
    /// ```
    pub async fn commit_until(
        mut self,
        deadline: Instant,
        interrupt: impl Future<Output = ()>,
    ) -> Result<PgCommitConfirmed, PgCommitError> {
        tokio::select! {
            biased;
            () = interrupt => return Err(PgCommitError::Interrupted),
            checked = until(deadline, self.validate()) => checked
                .map_err(|_| PgCommitError::DeadlineBeforeCommit)?
                .map_err(PgCommitError::Validation)?,
        }
        submit(deadline, self.commit()).await
    }
}

// A first poll can submit COMMIT. Cancelling afterwards cannot prove rollback.
async fn submit<T>(
    deadline: Instant,
    command: impl Future<Output = Result<T, CommitUnconfirmed>>,
) -> Result<T, PgCommitError> {
    if Instant::now() >= deadline {
        return Err(PgCommitError::DeadlineBeforeCommit);
    }
    // timeout_at polls the command before checking expiry. Check the clock first to distinguish
    // a missed submission from a lost acknowledgement.
    tokio::time::timeout_at(deadline, command)
        .await
        .map_err(|_| PgCommitError::AcknowledgementDeadline)?
        .map_err(PgCommitError::Unconfirmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn submission_separates_elapsed_validation_from_unacknowledged_commit() {
        let result = submit::<()>(Instant::now(), async { panic!("late COMMIT") }).await;
        assert!(
            matches!(result, Err(PgCommitError::DeadlineBeforeCommit)),
            "elapsed validation must prevent submission"
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(1);
        let result = submit::<()>(deadline, std::future::pending()).await;
        assert!(
            matches!(result, Err(PgCommitError::AcknowledgementDeadline)),
            "a pending COMMIT has an uncertain outcome"
        );
    }
}
