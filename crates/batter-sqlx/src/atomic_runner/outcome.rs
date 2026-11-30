//! Exhaustive atomic workflow outcomes, classified once at completion.
use crate::{
    PgCommitError, PgScopeLoss, PgTransactionError, SqlxFailure,
    atomic::{ChangeEvidence, Poison},
};
use std::{error::Error, fmt, sync::Arc};

/// Exhaustive disposition of a whole atomic workflow. Formatting is redacted;
/// domain outputs and original causes are retained for explicit reconciliation.
///
/// Only [`Self::Uncertain`] leaves the transaction's disposition unknown.
/// [`Self::CommitNotSubmitted`] is the runner's evidence that it never
/// submitted `COMMIT`; read its rustdoc for what that proves.
///
/// ```no_run
/// use batter_sqlx::{PgAtomicError, run_atomic};
/// # async fn example(pool: &sqlx::PgPool) {
/// let outcome = run_atomic(pool, async |scope| {
///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
/// }).await;
/// match outcome {
///     Ok(committed) => { let _ = committed; }
///     Err(PgAtomicError::Begin(cause)) => { let _ = cause; }
///     Err(PgAtomicError::Rejected(rolled_back)) => { let _ = rolled_back; }
///     Err(PgAtomicError::CommitNotSubmitted(evidence)) => { let _ = evidence.cause(); }
///     Err(PgAtomicError::Uncertain(reconcile)) => { let _ = reconcile; }
/// }
/// # }
/// ```
pub enum PgAtomicError<T, E> {
    /// Acquisition or setup failed before the callback was invoked.
    Begin(PgTransactionError),
    /// Domain rejection after acknowledged rollback of the original transaction.
    Rejected(E),
    /// The runner retired its session without submitting `COMMIT`, and never
    /// observed that the body changed the transaction, including through the
    /// probe it runs after a native failure that follows body SQL. Retains the
    /// body's provisional result and the first loss cause.
    ///
    /// Migration: an abandoned operation or a native statement failure that
    /// ended a scope was `PgAtomicUncertainty::ScopeLost`, and a native failure
    /// of the validation before `COMMIT` was `PgAtomicUncertainty::CommitUnconfirmed`.
    /// They are now this variant, except a native failure after body SQL whose
    /// probe observed a change, which stays `ScopeLost`. Exhaustive matches on
    /// `PgAtomicError` must handle this variant.
    CommitNotSubmitted(PgCommitNotSubmitted<T, E>),
    /// Disposition was not acknowledged; retains provisional output/rejection
    /// and its original failure.
    Uncertain(PgAtomicUncertainty<T, E>),
}

/// Only unacknowledged dispositions. Known begin failures and acknowledged
/// rejections cannot be constructed as members of this type, and nothing
/// converts a member into [`PgCommitNotSubmitted`].
///
/// ```
/// use batter_sqlx::{PgAtomicUncertainty, SqlxFailure};
/// fn reconcile(uncertain: PgAtomicUncertainty<i64, std::io::Error>) -> &'static str {
///     match uncertain {
///         // COMMIT was submitted; `cause` is the native failure that ended it.
///         PgAtomicUncertainty::CommitUnconfirmed { output: _, cause } => {
///             let _: SqlxFailure = cause;
///             "commit may have applied"
///         }
///         PgAtomicUncertainty::RollbackUnconfirmed { .. } => "rollback unacknowledged",
///         PgAtomicUncertainty::ScopeLost { .. } => "the body changed the transaction",
///     }
/// }
/// # let _ = reconcile;
/// ```
/// ```compile_fail,E0308
/// use batter_sqlx::{PgAtomicError, PgAtomicUncertainty};
/// let uncertain: PgAtomicUncertainty<(), ()> = PgAtomicError::Rejected(());
/// ```
pub enum PgAtomicUncertainty<T, E> {
    /// The body succeeded and `COMMIT` was submitted to the connection, but its
    /// acknowledgement was not observed. Any cause qualifies, including a
    /// server error answering `COMMIT`. No automatic replay.
    ///
    /// Migration: `cause` was `PgTransactionError`; it is now the native
    /// [`SqlxFailure`] that `PgTransactionError::Query` used to hold. A failed
    /// validation before `COMMIT` is no longer reported here: a native failure
    /// is [`PgAtomicError::CommitNotSubmitted`] and a transaction change is
    /// [`Self::ScopeLost`].
    CommitUnconfirmed {
        /// Provisional body output; not evidence of durable effects.
        output: T,
        /// Native failure of the submitted `COMMIT`.
        cause: SqlxFailure,
    },
    /// The body rejected, but rollback was not acknowledged.
    RollbackUnconfirmed {
        /// Original domain rejection.
        rejection: E,
        /// Original completion failure.
        cause: PgTransactionError,
    },
    /// The runner observed that SQL it did not issue changed its transaction:
    /// the transaction ended or was replaced, or its isolation or access mode
    /// changed, in a scope operation or in the validation before `COMMIT`. The
    /// runner never submitted `COMMIT`, but the changed transaction may have
    /// committed or prepared work. The callback result is retained, but no
    /// disposition can be confirmed.
    ///
    /// `cause` is [`PgScopeLoss::Transaction`] shared with the error the body
    /// received. It holds one of the three change variants of
    /// [`PgTransactionError`], or the native failure of validation or savepoint
    /// recovery after body SQL when the runner's probe of the same session then
    /// found the transaction ended, replaced or changed, or found it answering
    /// from a transaction block that no longer held the runner's savepoint.
    /// Abandonment and native failures without such evidence are
    /// [`PgAtomicError::CommitNotSubmitted`] instead.
    ScopeLost {
        /// Provisional result, including any returned operation/cleanup causes.
        result: Result<T, E>,
        /// First terminal cause: evidence of the transaction change.
        cause: PgScopeLoss,
    },
}

/// The runner retired its session without submitting `COMMIT`, and its
/// continuity checks never observed that the body changed the transaction.
///
/// The package constructs this only when the first terminal cause is an
/// abandoned operation ([`PgScopeLoss::OperationAbandoned`]) or a native
/// failure ([`PgTransactionError::Query`]), and no check observed a change:
///
/// - the failure came with no body SQL since continuity was last confirmed:
///   the validation immediately before `COMMIT`, or the setup of a later scope
///   operation. A failed profile check with an unchanged transaction is such a
///   native failure;
/// - the failure was in the validation or savepoint recovery that follows
///   body SQL, and the runner then probed the same session: it read the
///   original transaction, or rolled back to the runner's savepoint that only
///   the original transaction holds, or a probe statement failed with
///   `sqlx::Error::Io`, the variant SQLx returns when the connection itself
///   failed, so that nothing can answer on it.
///
/// Every other probe result is [`PgAtomicUncertainty::ScopeLost`] with the same
/// native cause: a transaction found ended, replaced or changed, and also any
/// probe statement that failed with another variant while the connection could
/// still answer. A server error can be a stale response to an earlier
/// statement, and a statement the server executed can still fail on the
/// client, for example when an asynchronous notification arrives first.
///
/// What it proves: no command from this runner can commit the transaction. It
/// never submitted `COMMIT`, and the session holding the transaction is retired
/// (dropped without pool return). If the body issued no transaction-control SQL
/// (`COMMIT`, `END`, `ROLLBACK`, `PREPARE TRANSACTION` or the like), the
/// transaction did not and cannot commit: PostgreSQL rolls back an open
/// transaction block, and never commits it, when its session ends. When the
/// probe reached the original transaction, the body had not ended it.
///
/// What it does not prove: rollback acknowledgement. The server may keep an
/// in-flight statement running, and hold the transaction's locks, until it
/// notices that the session ended. Transaction control the body issued itself
/// is not excluded when the connection failed, or the operation was
/// abandoned, before the probe could read the session, for example a body
/// `COMMIT` followed by a lost session: the continuity checks are not a
/// sandbox. Nothing here covers external effects, and this
/// value alone never authorizes replay; the one authorized rerun is
/// [`crate::run_atomic_profiled_rerun_in`].
///
/// [`Self::result`] is the body's provisional result: an output that never
/// committed, or the error the body returned after the loss.
///
/// ```no_run
/// use batter_sqlx::{PgAtomicError, PgScopeLoss, run_atomic};
/// # async fn example(pool: &sqlx::PgPool) {
/// let outcome = run_atomic(pool, async |scope| {
///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
/// }).await;
/// if let Err(PgAtomicError::CommitNotSubmitted(evidence)) = outcome {
///     let (provisional, cause) = evidence.into_parts();
///     // Never committed: `provisional` must not be published as a result.
///     let _ = provisional;
///     match cause {
///         PgScopeLoss::OperationAbandoned => { /* the body dropped an operation */ }
///         PgScopeLoss::Transaction(native) => { let _ = native; /* a native failure */ }
///     }
/// }
/// # }
/// ```
///
/// There is no public constructor, and no conversion from an uncertain outcome:
/// ```compile_fail,E0451
/// fn forge(
///     result: Result<(), ()>,
///     cause: batter_sqlx::PgScopeLoss,
/// ) -> batter_sqlx::PgCommitNotSubmitted<(), ()> {
///     batter_sqlx::PgCommitNotSubmitted { result, cause }
/// }
/// ```
/// ```compile_fail,E0277
/// fn convert(
///     uncertain: batter_sqlx::PgAtomicUncertainty<(), ()>,
/// ) -> batter_sqlx::PgCommitNotSubmitted<(), ()> {
///     uncertain.into()
/// }
/// ```
/// With no `From` impl but the reflexive one, rustc reports this as `E0308`:
/// ```compile_fail,E0308
/// fn convert(
///     error: batter_sqlx::PgAtomicError<(), ()>,
/// ) -> batter_sqlx::PgCommitNotSubmitted<(), ()> {
///     batter_sqlx::PgCommitNotSubmitted::from(error)
/// }
/// ```
pub struct PgCommitNotSubmitted<T, E> {
    result: Result<T, E>,
    cause: PgScopeLoss,
}

impl<T, E> PgCommitNotSubmitted<T, E> {
    /// The body's provisional result. The runner never committed it; unless the
    /// body issued transaction control itself before a loss the probe could
    /// not read, nothing of it committed. Never publish it as a result.
    pub fn result(&self) -> &Result<T, E> {
        &self.result
    }

    /// The first loss: [`PgScopeLoss::OperationAbandoned`], or
    /// [`PgScopeLoss::Transaction`] holding the native
    /// [`PgTransactionError::Query`] cause, shared with the error the body
    /// received when a scope operation failed.
    pub fn cause(&self) -> &PgScopeLoss {
        &self.cause
    }

    /// Take the provisional result and the first loss cause.
    pub fn into_parts(self) -> (Result<T, E>, PgScopeLoss) {
        (self.result, self.cause)
    }
}

impl<T, E> PgAtomicError<T, E> {
    // The scope lost its owner before completion. The runner never submitted
    // COMMIT; only observed change evidence leaves disposition uncertain. The
    // evidence travels beside the cause: a native cause followed by a probe
    // that observed change stays uncertain and keeps that native cause.
    pub(crate) fn scope_lost(result: Result<T, E>, poison: Poison) -> Self {
        let (cause, evidence) = poison.into_parts();
        match evidence {
            ChangeEvidence::NoneObserved => {
                Self::CommitNotSubmitted(PgCommitNotSubmitted { result, cause })
            }
            ChangeEvidence::Observed => {
                Self::Uncertain(PgAtomicUncertainty::ScopeLost { result, cause })
            }
        }
    }

    // The body succeeded and the owner's commit failed. Only a failure after
    // submission is an unconfirmed commit.
    pub(crate) fn commit_failed(output: T, error: PgCommitError) -> Self {
        match error {
            PgCommitError::NotSubmitted(evidence) => {
                Self::CommitNotSubmitted(PgCommitNotSubmitted {
                    result: Ok(output),
                    cause: PgScopeLoss::Transaction(Arc::new(PgTransactionError::Query(
                        evidence.into_cause(),
                    ))),
                })
            }
            PgCommitError::TransactionChanged(change) => {
                Self::Uncertain(PgAtomicUncertainty::ScopeLost {
                    result: Ok(output),
                    cause: PgScopeLoss::Transaction(Arc::new(change)),
                })
            }
            PgCommitError::Unconfirmed(unconfirmed) => {
                Self::Uncertain(PgAtomicUncertainty::CommitUnconfirmed {
                    output,
                    cause: unconfirmed.into_cause(),
                })
            }
        }
    }
}

impl<T, E> fmt::Debug for PgAtomicError<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl<T, E> fmt::Display for PgAtomicError<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Begin(_) => "PostgreSQL atomic workflow setup failed",
            Self::Rejected(_) => "PostgreSQL atomic workflow rejected and rolled back",
            Self::CommitNotSubmitted(_) => {
                "PostgreSQL atomic workflow ended before COMMIT was submitted"
            }
            Self::Uncertain(_) => "PostgreSQL atomic workflow disposition unconfirmed",
        })
    }
}
impl<T, E: Error + 'static> Error for PgAtomicError<T, E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Begin(cause) => Some(cause),
            Self::Rejected(error) => Some(error),
            Self::CommitNotSubmitted(evidence) => Some(&evidence.cause),
            Self::Uncertain(error) => error.source(),
        }
    }
}

impl<T, E> fmt::Debug for PgCommitNotSubmitted<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<T, E> fmt::Display for PgCommitNotSubmitted<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PostgreSQL atomic workflow ended before COMMIT was submitted")
    }
}

impl<T, E> Error for PgCommitNotSubmitted<T, E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

impl<T, E> fmt::Debug for PgAtomicUncertainty<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<T, E> fmt::Display for PgAtomicUncertainty<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CommitUnconfirmed { .. } => "PostgreSQL atomic workflow commit unconfirmed",
            Self::RollbackUnconfirmed { .. } => "PostgreSQL atomic workflow rollback unconfirmed",
            Self::ScopeLost { .. } => "PostgreSQL atomic workflow scope lost",
        })
    }
}

impl<T, E: Error + 'static> Error for PgAtomicUncertainty<T, E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::CommitUnconfirmed { cause, .. } => cause,
            Self::RollbackUnconfirmed { cause, .. } => cause,
            Self::ScopeLost { cause, .. } => cause,
        })
    }
}

#[cfg(test)]
mod tests;
