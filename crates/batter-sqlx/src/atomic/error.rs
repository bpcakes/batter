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
/// identity across error translation; change variants classify as
/// [`crate::PgAtomicUncertainty::ScopeLost`] while abandonment and unprobed
/// disconnects classify as [`crate::PgAtomicError::CommitNotSubmitted`].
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
/// acknowledgement; every variant retires the owner and never authorizes
/// replay. Migration: replaces `CommitUnconfirmed` (pre-commit validation
/// failures now return `NotSubmitted` or `TransactionChanged`).
///
/// ```no_run
/// use batter_sqlx::{PgCommitError, low_level::PgAtomicTransaction};
/// # async fn example(tx: PgAtomicTransaction) {
/// match tx.commit().await {
///     Ok(_committed) => {}
///     Err(PgCommitError::NotSubmitted(evidence)) => { let _ = evidence.cause(); }
///     Err(PgCommitError::TransactionChanged(change)) => { let _ = change; }
///     Err(PgCommitError::Unconfirmed(unconfirmed)) => { let _ = unconfirmed.cause(); }
/// }
/// # }
/// ```
pub enum PgCommitError {
    /// Pre-commit validation failed natively; `COMMIT` was never submitted.
    NotSubmitted(CommitNotSubmitted),
    /// Pre-commit validation observed the transaction end or change mode;
    /// holds a change variant of [`PgTransactionError`].
    TransactionChanged(PgTransactionError),
    /// `COMMIT` was submitted and its acknowledgement was not observed.
    Unconfirmed(CommitUnconfirmed),
}

impl PgCommitError {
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

/// Pre-commit validation failed natively so the owner retired without
/// submitting `COMMIT`. Does not confirm server rollback, exclude earlier
/// body transaction-control SQL or external effects, or authorize replay.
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
/// ```compile_fail,E0603
/// fn forge(cause: batter_sqlx::SqlxFailure) -> batter_sqlx::CommitNotSubmitted {
///     batter_sqlx::CommitNotSubmitted(cause)
/// }
/// ```
/// ```compile_fail,E0277
/// fn launder(unconfirmed: batter_sqlx::CommitUnconfirmed) -> batter_sqlx::CommitNotSubmitted {
///     unconfirmed.into()
/// }
/// ```
/// ```compile_fail,E0277
/// fn launder(
///     outcome: batter_sqlx::PgAtomicError<(), ()>,
/// ) -> batter_sqlx::CommitNotSubmitted {
///     outcome.into()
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

/// `COMMIT` was submitted without observed acknowledgement; the transaction
/// may have committed and the application must reconcile. Migration: retains
/// [`SqlxFailure`] directly instead of `PgTransactionError`; pre-commit
/// validation failures now use [`PgCommitError`].
///
/// ```no_run
/// use batter_sqlx::{PgCommitError, low_level::PgAtomicTransaction};
/// # async fn example(tx: PgAtomicTransaction) {
/// if let Err(PgCommitError::Unconfirmed(unconfirmed)) = tx.commit().await {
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
