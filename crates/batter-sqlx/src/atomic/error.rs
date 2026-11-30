use crate::SqlxFailure;
use std::{error::Error, fmt, sync::Arc};

/// Terminal transaction failure. No variant contains a reusable transaction.
pub enum PgTransactionError {
    /// The top-level transaction ended or changed identity.
    TransactionBoundaryLost,
    /// The required transaction isolation changed.
    TransactionIsolationChanged,
    /// The transaction read-only setting changed.
    TransactionAccessChanged,
    /// Original native failure, available for explicit inspection.
    Query(SqlxFailure),
}

impl From<sqlx::Error> for PgTransactionError {
    fn from(value: sqlx::Error) -> Self {
        Self::Query(value.into())
    }
}

impl fmt::Debug for PgTransactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PgTransactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TransactionBoundaryLost => "PostgreSQL transaction boundary lost",
            Self::TransactionIsolationChanged => "PostgreSQL transaction isolation changed",
            Self::TransactionAccessChanged => "PostgreSQL transaction access mode changed",
            Self::Query(_) => "PostgreSQL transaction query failed",
        })
    }
}

impl Error for PgTransactionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Query(error) => Some(error),
            _ => None,
        }
    }
}

/// What a terminal cause shows about the transaction an owner began. Decided
/// by the cause's variant alone, never by native error text or SQLSTATE.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ChangeEvidence {
    /// A native failure or an abandoned operation: continuity checks never
    /// reported that SQL the owner did not issue changed the transaction.
    NoneObserved,
    /// Validation observed the transaction end, or its isolation or access
    /// mode change. The replaced transaction may have committed work.
    Observed,
}

impl PgTransactionError {
    pub(crate) fn change_evidence(&self) -> ChangeEvidence {
        match self {
            Self::Query(_) => ChangeEvidence::NoneObserved,
            Self::TransactionBoundaryLost
            | Self::TransactionIsolationChanged
            | Self::TransactionAccessChanged => ChangeEvidence::Observed,
        }
    }
}

/// An operation rejection or terminal scope failure. Only `Application` permits
/// the canonical runner to keep using the recovered transaction.
pub enum PgScopeError<E> {
    /// Application returned an error. This alone is not outer rollback evidence;
    /// the canonical runner supplies the final disposition.
    Application(E),
    /// The transaction is no longer usable; the runner retains its loss cause.
    Terminal(PgScopeFailure<E>),
}

/// Why a scope cannot acknowledge disposition. Shared native causes keep their
/// identity even when the callback ignores, translates, or retries an error.
///
/// A runner classifies the first loss once, at completion, by variant alone:
/// [`Self::OperationAbandoned`] and a native [`PgTransactionError::Query`]
/// cause end the workflow as [`crate::PgAtomicError::CommitNotSubmitted`];
/// the boundary, isolation and access-mode variants are evidence that SQL the
/// runner did not issue changed its transaction, and end it as the uncertain
/// [`crate::PgAtomicUncertainty::ScopeLost`].
#[derive(Clone)]
pub enum PgScopeLoss {
    /// A polled operation was dropped before it returned a usable owner.
    OperationAbandoned,
    /// Original terminal database failure, not a synthesized replacement.
    Transaction(Arc<PgTransactionError>),
}

/// Only terminal scope failures; an ordinary application rejection cannot be
/// wrapped in this type. Recovery retains the concrete application error too.
/// ```compile_fail,E0308
/// use batter_sqlx::{PgScopeError, PgScopeFailure};
/// let terminal: PgScopeFailure<()> = PgScopeError::Application(());
/// ```
pub enum PgScopeFailure<E> {
    /// Setup, continuity, or completion failed after an otherwise successful body.
    Transaction(Arc<PgTransactionError>),
    /// Application failed and savepoint cleanup or revalidation also failed.
    Recovery {
        /// Original application error.
        application: E,
        /// Original recovery failure.
        recovery: Arc<PgTransactionError>,
    },
    /// A previous polled operation was abandoned, without a returned DB error.
    OperationAbandoned,
}

impl PgScopeLoss {
    pub(crate) fn change_evidence(&self) -> ChangeEvidence {
        match self {
            Self::OperationAbandoned => ChangeEvidence::NoneObserved,
            Self::Transaction(cause) => cause.change_evidence(),
        }
    }
}

impl<E> PgScopeFailure<E> {
    pub(crate) fn loss(&self) -> PgScopeLoss {
        match self {
            Self::Transaction(cause)
            | Self::Recovery {
                recovery: cause, ..
            } => PgScopeLoss::Transaction(Arc::clone(cause)),
            Self::OperationAbandoned => PgScopeLoss::OperationAbandoned,
        }
    }
}

impl<E> From<PgTransactionError> for PgScopeFailure<E> {
    fn from(cause: PgTransactionError) -> Self {
        Self::Transaction(Arc::new(cause))
    }
}

impl<E> From<PgScopeLoss> for PgScopeFailure<E> {
    fn from(cause: PgScopeLoss) -> Self {
        match cause {
            PgScopeLoss::Transaction(cause) => Self::Transaction(cause),
            PgScopeLoss::OperationAbandoned => Self::OperationAbandoned,
        }
    }
}

impl<E> fmt::Debug for PgScopeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<E> fmt::Display for PgScopeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Application(_) => "PostgreSQL application scope failed",
            Self::Terminal(_) => "PostgreSQL scope terminated",
        })
    }
}

impl<E: Error + 'static> Error for PgScopeError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::Application(error) => error,
            Self::Terminal(error) => error,
        })
    }
}

impl fmt::Debug for PgScopeLoss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PgScopeLoss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OperationAbandoned => "PostgreSQL scope operation abandoned",
            Self::Transaction(_) => "PostgreSQL scope transaction lost",
        })
    }
}

impl Error for PgScopeLoss {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::OperationAbandoned => None,
            Self::Transaction(cause) => Some(cause.as_ref()),
        }
    }
}

impl<E> fmt::Debug for PgScopeFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<E> fmt::Display for PgScopeFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Transaction(_) => "PostgreSQL scope transaction failed",
            Self::Recovery { .. } => "PostgreSQL scope and recovery failed",
            Self::OperationAbandoned => "PostgreSQL scope operation abandoned",
        })
    }
}

impl<E: Error + 'static> Error for PgScopeFailure<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transaction(cause)
            | Self::Recovery {
                recovery: cause, ..
            } => Some(cause.as_ref()),
            Self::OperationAbandoned => None,
        }
    }
}

/// Why [`crate::low_level::PgAtomicTransaction::commit`] returned no
/// acknowledgement. Every variant consumed and retired the owner; none returns
/// it or authorizes replay. The variants follow the one point that decides
/// what is known: whether this owner submitted `COMMIT`.
///
/// Migration: `commit` returned `Result<PgCommitConfirmed, CommitUnconfirmed>`
/// and now returns `Result<PgCommitConfirmed, PgCommitError>`. A failed
/// validation before `COMMIT` used to be reported as [`CommitUnconfirmed`];
/// it is now [`Self::NotSubmitted`] or [`Self::TransactionChanged`].
///
/// ```no_run
/// use batter_sqlx::{PgCommitError, low_level::PgAtomicTransaction};
/// # async fn example(tx: PgAtomicTransaction) {
/// match tx.commit().await {
///     Ok(_committed) => { /* release the retained outputs */ }
///     // This owner never submitted COMMIT. Unless the transaction's SQL
///     // issued transaction control itself, nothing of it committed.
///     Err(PgCommitError::NotSubmitted(evidence)) => { let _ = evidence.cause(); }
///     // SQL this owner did not issue changed the transaction: reconcile.
///     Err(PgCommitError::TransactionChanged(change)) => { let _ = change; }
///     // COMMIT was submitted and not acknowledged: reconcile.
///     Err(PgCommitError::Unconfirmed(unconfirmed)) => { let _ = unconfirmed.cause(); }
/// }
/// # }
/// ```
pub enum PgCommitError {
    /// Validation immediately before `COMMIT` failed with a native error, so
    /// this owner never submitted `COMMIT`. No command of this owner can commit
    /// the transaction any more; see [`CommitNotSubmitted`] for what that
    /// proves and what it does not.
    NotSubmitted(CommitNotSubmitted),
    /// Validation immediately before `COMMIT` observed the transaction end, or
    /// its isolation or access mode change. This owner did not submit
    /// `COMMIT`, but SQL it did not issue changed the transaction and may have
    /// committed or prepared work. Holds one of the three change variants of
    /// [`PgTransactionError`]. The outcome is uncertain, and it is not an
    /// unconfirmed commit.
    TransactionChanged(PgTransactionError),
    /// `COMMIT` was submitted to the connection and its acknowledgement was not
    /// observed. The transaction may or may not have committed.
    Unconfirmed(CommitUnconfirmed),
}

impl PgCommitError {
    // Validation failed before submission. The variant alone decides: a native
    // failure is no evidence of change; a change variant is.
    pub(crate) fn before_submission(cause: PgTransactionError) -> Self {
        match cause {
            PgTransactionError::Query(native) => Self::NotSubmitted(CommitNotSubmitted(native)),
            PgTransactionError::TransactionBoundaryLost
            | PgTransactionError::TransactionIsolationChanged
            | PgTransactionError::TransactionAccessChanged => Self::TransactionChanged(cause),
        }
    }
}

impl fmt::Debug for PgCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PgCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotSubmitted(_) => "PostgreSQL commit not submitted",
            Self::TransactionChanged(_) => "PostgreSQL transaction changed before commit",
            Self::Unconfirmed(_) => "PostgreSQL commit unconfirmed",
        })
    }
}

impl Error for PgCommitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::NotSubmitted(evidence) => evidence,
            Self::TransactionChanged(cause) => cause,
            Self::Unconfirmed(unconfirmed) => unconfirmed,
        })
    }
}

/// The low-level owner never submitted `COMMIT`: validation immediately before
/// it failed with a native error, and the owner was consumed and retired.
///
/// What this proves: no command of this owner can commit the transaction any
/// more. If the transaction's SQL issued no transaction control (`COMMIT`,
/// `ROLLBACK`, `PREPARE TRANSACTION` or the like), the transaction did not and
/// cannot commit: PostgreSQL ends an open transaction block without committing
/// when its session ends. What it does not prove: rollback acknowledgement,
/// that the server has already ended the session (it can hold the
/// transaction's locks until it notices), or anything about external effects.
/// A native failure can also hide transaction control that the transaction's
/// own SQL issued earlier. It never authorizes replay by itself.
///
/// ```no_run
/// use batter_sqlx::{PgCommitError, low_level::PgAtomicTransaction};
/// # async fn example(tx: PgAtomicTransaction) {
/// if let Err(PgCommitError::NotSubmitted(evidence)) = tx.commit().await {
///     let native: batter_sqlx::SqlxFailure = evidence.into_cause();
///     let _ = native.class();
/// }
/// # }
/// ```
///
/// There is no public constructor and no conversion from
/// [`CommitUnconfirmed`]:
/// ```compile_fail,E0423
/// fn forge(cause: batter_sqlx::SqlxFailure) -> batter_sqlx::CommitNotSubmitted {
///     batter_sqlx::CommitNotSubmitted(cause)
/// }
/// ```
/// ```compile_fail,E0308
/// fn launder(unconfirmed: batter_sqlx::CommitUnconfirmed) -> batter_sqlx::CommitNotSubmitted {
///     unconfirmed
/// }
/// ```
pub struct CommitNotSubmitted(pub(crate) SqlxFailure);

impl CommitNotSubmitted {
    /// Inspect the native validation failure explicitly.
    pub fn cause(&self) -> &SqlxFailure {
        &self.0
    }

    /// Retain the native validation failure in a domain error.
    pub fn into_cause(self) -> SqlxFailure {
        self.0
    }
}

impl fmt::Debug for CommitNotSubmitted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for CommitNotSubmitted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PostgreSQL commit not submitted")
    }
}

impl Error for CommitNotSubmitted {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// `COMMIT` was submitted to the connection and its acknowledgement was not
/// observed. The transaction may or may not have committed: a native error
/// can answer a `COMMIT` the server already applied, or arrive after a lost
/// connection. This never authorizes replay or returns an owner. Cancellation
/// of the commit future produces no returned value at all and must also be
/// reconciled by the application as an uncertain outcome. It is constructed
/// only after `COMMIT` was handed to the native connection.
///
/// Migration: the retained cause is the native [`SqlxFailure`] that ended the
/// submitted `COMMIT`. [`Self::cause`] and [`Self::into_cause`] returned
/// `PgTransactionError`; replace `PgTransactionError::Query(failure)` patterns
/// with the failure itself. A failed validation before `COMMIT` is no longer
/// reported here; see [`PgCommitError`].
///
/// ```no_run
/// use batter_sqlx::{PgCommitError, low_level::PgAtomicTransaction};
/// # async fn example(tx: PgAtomicTransaction) {
/// if let Err(PgCommitError::Unconfirmed(unconfirmed)) = tx.commit().await {
///     // Before: `let PgTransactionError::Query(native) = unconfirmed.into_cause()`.
///     let native: batter_sqlx::SqlxFailure = unconfirmed.into_cause();
///     let _ = native.class();
/// }
/// # }
/// ```
pub struct CommitUnconfirmed(pub(crate) SqlxFailure);

impl CommitUnconfirmed {
    /// Inspect the retained native cause explicitly.
    pub fn cause(&self) -> &SqlxFailure {
        &self.0
    }

    /// Retain the native cause when translating into a domain uncertainty error.
    pub fn into_cause(self) -> SqlxFailure {
        self.0
    }
}

impl fmt::Debug for CommitUnconfirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for CommitUnconfirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PostgreSQL commit unconfirmed")
    }
}

impl Error for CommitUnconfirmed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}
