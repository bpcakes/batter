//! Exhaustive atomic workflow outcomes, classified once at completion.
use crate::{
    PgCommitError, PgScopeLoss, PgTransactionError, SqlxFailure,
    atomic::{ChangeEvidence, Poison},
};
use std::{error::Error, fmt, sync::Arc};

/// Exhaustive disposition of a whole atomic workflow. Formatting is redacted;
/// domain outputs and original causes are retained for explicit reconciliation.
///
/// The variants state what the runner did with its transaction: it
/// acknowledged `COMMIT` (`Ok`) or `ROLLBACK` ([`Self::Rejected`]), failed to
/// set it up before the body ran ([`Self::Begin`]; setup can fail after
/// `BEGIN`, and the session is then retired with nothing of the body in it),
/// retired it without submitting `COMMIT` ([`Self::CommitNotSubmitted`]), or
/// cannot confirm its completion ([`Self::Uncertain`]). Durable effects of
/// transaction control the body issued itself are a separate question:
/// [`PgCommitNotSubmitted`]'s rustdoc states when its evidence excludes them
/// and when it does not. This rustdoc, its variants' and
/// [`PgCommitNotSubmitted`]'s state the classification rules. Match the
/// variants exhaustively, as below, instead of classifying causes, error text
/// or SQLSTATEs to decide whether a workflow committed.
///
/// After body SQL has run, the runner's next statement is a continuity reading
/// that takes no values and is parsed afresh; when the operation returned
/// `Err`, only the rollback to and release of the runner's own savepoint come
/// before it. The declared profile's bound check runs before each scope
/// operation's work and before `COMMIT`, where no body SQL has run since such
/// a reading, and never after body SQL. Profile drift a body makes inside an
/// operation is therefore found by the next check, before the next operation's
/// work or before `COMMIT` is submitted, and the workflow ends
/// [`Self::CommitNotSubmitted`]. A rejection's `ROLLBACK` follows a continuity
/// reading without a profile check. A body that replaces the prepared profile
/// check can hide profile drift from it.
///
/// Migration: profile drift that a body made inside a scope operation failed
/// that operation. The operation now returns its result, and the drift fails
/// the next operation before its work or the validation before `COMMIT`. A
/// profiled rejection no longer checks the profile before `ROLLBACK`: drift
/// made in the operation before it, or by another session, now ends as
/// [`Self::Rejected`], where it ended as a failed operation or as
/// [`PgAtomicUncertainty::RollbackUnconfirmed`].
///
/// Interruption is not one of these outcomes. Dropping a runner's future
/// yields nothing. When the budget of a budgeted runner (`run_atomic_in` and
/// its siblings) ends, the runner returns the result its workflow had already
/// completed, whatever it is, [`Self::CommitNotSubmitted`] included; without
/// one, a fail-fast policy runner whose whole `ROLLBACK` was acknowledged
/// first returns the policy error built from [`crate::PgScopeRolledBack`];
/// otherwise it returns `OperationError::Interrupted`, which is never
/// [`Self::CommitNotSubmitted`]. A scope operation dropped inside a body that
/// then continues is [`PgScopeLoss::OperationAbandoned`] and ends as
/// [`Self::CommitNotSubmitted`].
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
    /// The runner retired its session without submitting `COMMIT`.
    /// [`PgCommitNotSubmitted`] states when, and what that proves. Retains the
    /// body's provisional result and the first loss cause.
    ///
    /// Migration: an abandoned operation or a native statement failure that
    /// ended a scope was `PgAtomicUncertainty::ScopeLost`, and a native failure
    /// of the validation before `COMMIT` was `PgAtomicUncertainty::CommitUnconfirmed`.
    /// They are now this variant, except where [`PgCommitNotSubmitted`] says
    /// they stay [`PgAtomicUncertainty::ScopeLost`]. Exhaustive matches on
    /// `PgAtomicError` must handle this variant; a wildcard arm now receives
    /// it, and its fixed `Display` text is "PostgreSQL atomic workflow ended
    /// before COMMIT was submitted" where those outcomes printed "PostgreSQL
    /// atomic workflow disposition unconfirmed".
    CommitNotSubmitted(PgCommitNotSubmitted<T, E>),
    /// Disposition was not acknowledged; retains provisional output/rejection
    /// and its original failure. Reconcile it; do not rerun the workflow on
    /// this outcome.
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
    /// The body succeeded and `COMMIT` was submitted to the connection, but its
    /// acknowledgement was not observed. Any cause qualifies, including a
    /// server error answering `COMMIT`. No automatic replay.
    ///
    /// Migration: `cause` was `PgTransactionError`; it is now the native
    /// [`SqlxFailure`] that `PgTransactionError::Query` used to hold, and so is
    /// the outcome's `source()`: downcast it to `SqlxFailure`, not
    /// `PgTransactionError`. A failed validation before `COMMIT` is no longer
    /// reported here: a native failure is [`PgAtomicError::CommitNotSubmitted`]
    /// and a transaction change is [`Self::ScopeLost`].
    CommitUnconfirmed {
        /// Provisional body output; not evidence of durable effects.
        output: T,
        /// Native failure of the submitted `COMMIT`.
        cause: SqlxFailure,
    },
    /// The body rejected, and the runner's completion by rollback was not
    /// acknowledged: the validation before `ROLLBACK` or `ROLLBACK` itself
    /// failed, so `ROLLBACK` may never have been submitted.
    RollbackUnconfirmed {
        /// Original domain rejection.
        rejection: E,
        /// Original completion failure.
        cause: PgTransactionError,
    },
    /// The runner observed, or could not exclude while the session could still
    /// answer, that SQL it did not issue changed its transaction: the
    /// transaction ended or was replaced, or its isolation or access mode
    /// changed, in a scope operation or in the validation before `COMMIT`; or
    /// after body SQL no continuity reading identified the original
    /// transaction. The runner never submitted `COMMIT`, but a changed
    /// transaction may have committed or prepared work. The callback result is
    /// retained, but no disposition can be confirmed.
    ///
    /// `cause` is [`PgScopeLoss::Transaction`] shared with the error the body
    /// received. It holds one of the three change variants of
    /// [`PgTransactionError`], or a native failure after body SQL that no
    /// reading resolved: the runner's probe of the same session found the
    /// transaction ended, replaced or changed, or could not read it while the
    /// connection still answered, or could not confirm the savepoint the runner
    /// still held (its rollback to it failed while the connection could still
    /// answer); or the runner's `RELEASE` of its operation savepoint failed
    /// without a failed connection. Either savepoint case follows, for example,
    /// a body that rolled back past the savepoint to an earlier application
    /// savepoint; a transient failure of the check is treated the same way.
    /// Abandonment and native failures without such evidence are
    /// [`PgAtomicError::CommitNotSubmitted`] instead.
    ///
    /// No profile check runs after body SQL, so a changed transaction is never
    /// reported as profile drift; [`PgCommitNotSubmitted`] states how
    /// validation reads and how a failed validation ends.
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
/// - the failure came with no body SQL since a continuity reading last
///   identified the original transaction: the validation immediately before
///   `COMMIT`, the setup of a later scope operation, or the whole `ROLLBACK`
///   after a fail-fast rejection. The declared profile's check runs only at
///   the first two, so its failure is always such a native failure;
/// - the failure was in the validation or savepoint recovery that follows
///   body SQL, and the runner then probed the same session: a continuity
///   reading found the original transaction and, if the runner still held its
///   savepoint at the failed step, a rollback to that savepoint succeeded,
///   before that reading or right after it; or a probe statement failed with
///   an `sqlx::Error::Io` whose kind shows that the connection itself is gone
///   (end of stream, reset, aborted, broken pipe, not connected, timed out),
///   so that nothing can answer on it;
/// - the runner's `RELEASE` of its operation savepoint, right after a reading
///   identified the original transaction, failed in such a failed connection.
///
/// After body SQL has run, the runner's next statement is a continuity
/// reading; when the operation returned `Err`, only the rollback to and
/// release of its own savepoint come before it. The declared profile's bound
/// check runs before each scope operation's work and before `COMMIT`, where no
/// body SQL has run since such a reading, and never after body SQL, so a
/// changed transaction is never reported as profile drift. Drift a body makes
/// inside an operation is found by the next check, as a failure of the first
/// kind above, before more work runs and before `COMMIT` is submitted; a
/// rejection's `ROLLBACK` follows a continuity reading without a profile
/// check. A reading, or a savepoint statement before it, that fails as a
/// whole, for any reason, is a native failure of the second kind above and is
/// probed. The probe's rollback to the runner's savepoint undoes what the body
/// changed inside the operation, its access mode and settings included, so a
/// reading after it that identifies the original transaction ends here. That
/// is accurate: nothing committed, and PostgreSQL's protocol reports nothing
/// more about a statement that failed as a whole. A rollback to a savepoint
/// cannot hide a commit, or an ended or replaced transaction: those are found
/// by the reading and stay [`PgAtomicUncertainty::ScopeLost`].
///
/// Every other result is [`PgAtomicUncertainty::ScopeLost`] with the same
/// native cause: a transaction found ended, replaced or changed, and also any
/// failure, of any other variant or I/O kind, that left the transaction
/// unread while the connection could still answer. A server error can be a
/// stale response to an earlier statement, a statement the server executed can
/// still fail on the client when an asynchronous notification arrives first,
/// and a transient socket error leaves the connection usable. A successful
/// rollback to the runner's savepoint identifies nothing by itself: a
/// replacement block can hold a savepoint of the same name.
///
/// Every continuity reading is parsed afresh through the simple-query protocol
/// from text that names only `pg_catalog` objects, so no prepared statement
/// answers for it, and a type or operator the body placed in the search path
/// can neither answer for the original transaction nor run inside the reading.
/// The profile check is the prepared statement the pool's hooks also run, and
/// the runner compares no continuity from it. A body that replaces it can hide
/// profile drift from the check; it cannot make a committed body look
/// uncommitted, because a continuity reading after the body's SQL has already
/// identified the original transaction.
///
/// Guarantee boundary: the runner's savepoint names are generated and never
/// given to the body. A body that obtains one, from monitoring views for
/// example, and releases, rolls back to or recreates that savepoint, or that
/// forges other runner-owned session state such as the runner's prepared
/// statements, is outside these guarantees. The runner detects a removed
/// savepoint only when one of its own statements touches it, and a savepoint
/// recreated under the runner's name is not detected at all.
///
/// What it proves: no command from this runner can commit the transaction. It
/// never submitted `COMMIT`, and the session holding the transaction is retired
/// (dropped without pool return). If the body issued no transaction-control SQL
/// (`COMMIT`, `END`, `ROLLBACK`, `PREPARE TRANSACTION` or the like), the
/// transaction did not and cannot commit: PostgreSQL rolls back an open
/// transaction block, and never commits it, when its session ends. When a
/// reading identified the original transaction, the body had not ended it.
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
/// [`Self::result`] is the body's provisional result: an output the runner
/// never committed, or the error the body returned after the loss.
///
/// ```no_run
/// use batter_sqlx::{PgAtomicError, PgScopeLoss, run_atomic};
/// # async fn example(pool: &sqlx::PgPool) {
/// let outcome = run_atomic(pool, async |scope| {
///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
/// }).await;
/// if let Err(PgAtomicError::CommitNotSubmitted(evidence)) = outcome {
///     let (provisional, cause) = evidence.into_parts();
///     // The runner never committed it: never publish `provisional` as a result.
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
    ///
    /// Inspect it by reference, for example to log which way the body ended,
    /// while the evidence stays whole:
    ///
    /// ```no_run
    /// use batter_sqlx::{PgAtomicError, run_atomic};
    /// # async fn example(pool: &sqlx::PgPool) {
    /// let outcome = run_atomic(pool, async |scope| {
    ///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
    /// }).await;
    /// if let Err(PgAtomicError::CommitNotSubmitted(evidence)) = &outcome {
    ///     let ended = match evidence.result() {
    ///         // An output the runner never committed: not a value to return.
    ///         Ok(_provisional) => "returned an uncommitted output",
    ///         // The error the body returned after the loss.
    ///         Err(_rejection) => "returned an error after the loss",
    ///     };
    ///     let _ = ended;
    /// }
    /// # }
    /// ```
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
    // COMMIT; only change evidence, observed or not excluded, leaves
    // disposition uncertain. The evidence travels beside the cause: a native
    // cause that no reading resolved stays uncertain and keeps that cause.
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
