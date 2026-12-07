use crate::{
    PgCommitError, PgScopeLoss, PgTransactionError, SqlxFailure,
    atomic::{ChangeEvidence, Poison},
};
use std::{error::Error, fmt, sync::Arc};

/// Exhaustive disposition of an atomic workflow; formatting is redacted and
/// original causes are retained. Profile checks run before work and before
/// `COMMIT` (never after body SQL); match exhaustively instead of classifying
/// error text or SQLSTATEs.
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
    /// Runner retired its session without submitting `COMMIT`; see
    /// [`PgCommitNotSubmitted`]. Migration: previously reported under
    /// `Uncertain` (`ScopeLost` or `CommitUnconfirmed`).
    CommitNotSubmitted(PgCommitNotSubmitted<T, E>),
    /// Disposition was not acknowledged; reconcile rather than rerunning.
    Uncertain(PgAtomicUncertainty<T, E>),
}

/// Unacknowledged workflow dispositions; cannot be constructed from known begin
/// failures or rejections, or converted into [`PgCommitNotSubmitted`].
///
/// ```
/// use batter_sqlx::{PgAtomicUncertainty, SqlxFailure};
/// fn reconcile(uncertain: PgAtomicUncertainty<i64, std::io::Error>) -> &'static str {
///     match uncertain {
///         PgAtomicUncertainty::CommitUnconfirmed { output: _, cause } => {
///             let _: SqlxFailure = cause;
///             "commit may have applied"
///         }
///         PgAtomicUncertainty::RollbackUnconfirmed { .. } => "rollback unacknowledged",
///         PgAtomicUncertainty::ScopeLost { .. } => "the transaction may have been changed",
///     }
/// }
/// # let _ = reconcile;
/// ```
/// ```compile_fail,E0308
/// use batter_sqlx::{PgAtomicError, PgAtomicUncertainty};
/// let uncertain: PgAtomicUncertainty<(), ()> = PgAtomicError::Rejected(());
/// ```
pub enum PgAtomicUncertainty<T, E> {
    /// `COMMIT` was submitted without observed acknowledgement. Migration:
    /// `cause` is now [`SqlxFailure`] directly; pre-commit validation failures
    /// report `CommitNotSubmitted` or `ScopeLost`.
    CommitUnconfirmed {
        /// Provisional body output; not evidence of durable effects.
        output: T,
        /// Native failure of the submitted `COMMIT`.
        cause: SqlxFailure,
    },
    /// Body rejected and rollback completion was not acknowledged.
    RollbackUnconfirmed {
        /// Original domain rejection.
        rejection: E,
        /// Original completion failure.
        cause: PgTransactionError,
    },
    /// Continuity checks observed, or could not exclude while the session
    /// remained responsive, that external SQL changed the transaction.
    ScopeLost {
        /// Provisional result, including any returned operation/cleanup causes.
        result: Result<T, E>,
        /// First terminal cause: evidence of the transaction change.
        cause: PgScopeLoss,
    },
}

/// Runner retired its session without submitting `COMMIT` and continuity checks
/// observed no transaction change. Does not confirm server rollback, exclude
/// body transaction-control SQL before a disconnect/abandonment, or authorize
/// replay by itself (use [`crate::run_atomic_profiled_rerun_in`]).
///
/// ```no_run
/// use batter_sqlx::{PgAtomicError, PgScopeLoss, run_atomic};
/// # async fn example(pool: &sqlx::PgPool) {
/// let outcome = run_atomic(pool, async |scope| {
///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
/// }).await;
/// if let Err(PgAtomicError::CommitNotSubmitted(evidence)) = outcome {
///     let (provisional, cause) = evidence.into_parts();
///     let _ = provisional;
///     match cause {
///         PgScopeLoss::OperationAbandoned => {}
///         PgScopeLoss::Transaction(native) => { let _ = native; }
///     }
/// }
/// # }
/// ```
///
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
    /// Provisional body result; the runner never committed it, so never publish
    /// an `Ok` value as durable.
    ///
    /// ```no_run
    /// use batter_sqlx::{PgAtomicError, run_atomic};
    /// # async fn example(pool: &sqlx::PgPool) {
    /// let outcome = run_atomic(pool, async |scope| {
    ///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
    /// }).await;
    /// if let Err(PgAtomicError::CommitNotSubmitted(evidence)) = &outcome {
    ///     let ended = match evidence.result() {
    ///         Ok(_provisional) => "returned an uncommitted output",
    ///         Err(_rejection) => "returned an error after the loss",
    ///     };
    ///     let _ = ended;
    /// }
    /// # }
    /// ```
    pub fn result(&self) -> &Result<T, E> {
        &self.result
    }

    /// First loss cause (`OperationAbandoned` or native `Transaction` failure).
    pub fn cause(&self) -> &PgScopeLoss {
        &self.cause
    }

    /// Take the provisional result and the first loss cause.
    pub fn into_parts(self) -> (Result<T, E>, PgScopeLoss) {
        (self.result, self.cause)
    }
}

impl<T, E> PgAtomicError<T, E> {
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
