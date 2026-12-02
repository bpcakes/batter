//! The exhaustive outcome of a decision read that returned no result.
use crate::SqlxFailure;
use batter_core::operation::Interruption;
use std::{error::Error, fmt};

/// How far an interrupted decision read got.
///
/// Only [`Self::Acquisition`] shows that the statement was never sent:
///
/// ```
/// use batter_core::operation::Interruption;
/// use batter_sqlx::{PgDecisionError, PgDecisionStage};
///
/// fn never_sent(error: &PgDecisionError) -> bool {
///     matches!(
///         error,
///         PgDecisionError::Arguments(_)
///             | PgDecisionError::StatementCacheDisabled
///             | PgDecisionError::Acquisition(_)
///             | PgDecisionError::Interrupted { stage: PgDecisionStage::Acquisition, .. }
///     )
/// }
/// let error = PgDecisionError::Interrupted {
///     reason: Interruption::DeadlineExceeded,
///     stage: PgDecisionStage::Statement,
/// };
/// assert!(!never_sent(&error));
/// assert_eq!(
///     error.to_string(),
///     "PostgreSQL decision read exceeded its deadline after its statement may have been sent",
/// );
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgDecisionStage {
    /// Stopped before statement dispatch, including during pool acquisition
    /// or at the handoff from a verified checkout. SQLx never received the
    /// decision statement, so the server cannot have run it.
    Acquisition,
    /// Stopped after SQLx received the statement on the acquired connection
    /// and before its result was observed. The server may have received it,
    /// may have run it or may still be running it; an autocommitted write may
    /// commit after the interruption.
    Statement,
}

/// Why a decision read returned no result, as one exhaustive state.
///
/// Debug and Display are fixed and omit native contents. The [`SqlxFailure`]
/// payloads and [`Error::source`] keep the native cause for explicit, trusted
/// inspection. No variant authorizes a retry.
///
/// Migration: `PgDecisionError::ArgumentsTaken` was removed because
/// [`super::PgDecisionQuery`] cannot have its bind arguments taken externally.
/// Exhaustive matches must replace `ArgumentsTaken` and handle
/// [`Self::MultipleRows`] when a single-row decision (`fetch_one` or
/// `fetch_optional`) completes with more than one row.
///
/// ```no_run
/// use batter_sqlx::{PgDecisionError, PgDecisionQuery, PgDecisionRead, PgDecisionStage};
/// # async fn example(decision: PgDecisionRead<'_>) {
/// match decision.fetch_optional(PgDecisionQuery::scalar::<i64>("SELECT 1")).await {
///     Ok(row) => {
///         // Act on the observed result.
///         let _ = row;
///     }
///     Err(PgDecisionError::Arguments(_))
///     | Err(PgDecisionError::StatementCacheDisabled)
///     | Err(PgDecisionError::Acquisition(_))
///     | Err(PgDecisionError::Interrupted { stage: PgDecisionStage::Acquisition, .. }) => {
///         // The statement was never sent.
///     }
///     Err(PgDecisionError::Interrupted { stage: PgDecisionStage::Statement, .. }) => {
///         // It may have run, and a write may have committed: there is no decision.
///     }
///     Err(PgDecisionError::NoCommand) => {
///         // The text held no SQL command; nothing ran and there is no decision.
///     }
///     Err(PgDecisionError::MultipleRows) => {
///         // The command completed on the server with >1 row; no decoder ran and
///         // any autocommitted write in the statement committed.
///     }
///     Err(PgDecisionError::Statement(failure)) => {
///         // Whether it ran or committed is unknown; failure.native() is a diagnostic
///         // for trusted code, and class() never authorizes replay.
///         let _ = failure.class();
///     }
/// }
/// # }
/// ```
pub enum PgDecisionError {
    /// Encoding the query's bind arguments failed (for example exceeding
    /// PostgreSQL's `65,535`-parameter count limit or `i32::MAX`-byte binary
    /// parameter size limit), and the read found it before acquiring a
    /// connection: nothing was sent. The payload is SQLx's encode error.
    Arguments(SqlxFailure),
    /// The pool supplied no connection, so the statement was never sent: SQLx's
    /// acquisition error, such as a closed pool, a refused login, or its own
    /// acquire timeout, which is also what a profiled pool's repeatedly failing
    /// session setup produces.
    Acquisition(SqlxFailure),
    /// The verified session has no prepared statement cache. The decision was
    /// never sent and the connection was retired.
    /// Migration: exhaustive matches on `PgDecisionError` must handle
    /// `StatementCacheDisabled` as a never-sent configuration failure.
    StatementCacheDisabled,
    /// The statement's text held no SQL command (for example it was empty or
    /// only a comment): PostgreSQL answered with EmptyQueryResponse instead of
    /// completing a command, so nothing ran. An empty result is not reported
    /// for it, since that would look like a genuine negative decision.
    NoCommand,
    /// A single-row decision (`fetch_one` or `fetch_optional`) completed on
    /// PostgreSQL with more than one row. The connection was retired in the
    /// same poll without invoking any row decoder. Because the statement
    /// completed on the server, any write it performed committed.
    /// Migration: `fetch_one` and `fetch_optional` now fail closed with
    /// `MultipleRows` instead of returning the first row and discarding the rest.
    MultipleRows,
    /// Cancellation or the deadline stopped the read before it observed a result.
    Interrupted {
        /// Which of the two stopped it.
        reason: Interruption,
        /// Whether SQLx could have sent the statement.
        stage: PgDecisionStage,
    },
    /// SQLx reported an error after the read acquired its connection, while
    /// preparing, sending, reading or decoding the statement: a database error,
    /// such as SQLSTATE 42601 for more than one command; `RowNotFound` from
    /// `fetch_one`; a decode or mapping error; or a transport failure. The
    /// native cause is a diagnostic only: it does not establish whether the
    /// statement was sent, ran or committed, since a `try_map` mapper can
    /// return any `sqlx::Error`, an encode error included, after a committed
    /// write. Treat a write's outcome as unknown.
    Statement(SqlxFailure),
}

impl fmt::Debug for PgDecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PgDecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arguments(_) => f.write_str(
                "PostgreSQL decision read could not encode its arguments; nothing was sent",
            ),
            Self::Acquisition(_) => f.write_str("PostgreSQL decision read acquired no connection"),
            Self::StatementCacheDisabled => f.write_str(
                "PostgreSQL decision read requires an enabled statement cache; decision was not sent",
            ),
            Self::NoCommand => {
                f.write_str("PostgreSQL decision statement held no command; nothing ran")
            }
            Self::MultipleRows => f.write_str(
                "PostgreSQL decision read returned more than one row for a single-row decision",
            ),
            Self::Interrupted { reason, stage } => {
                let reason = match reason {
                    Interruption::Cancelled => "cancelled",
                    Interruption::DeadlineExceeded => "exceeded its deadline",
                };
                let stage = match stage {
                    PgDecisionStage::Acquisition => "before its statement was sent",
                    PgDecisionStage::Statement => "after its statement may have been sent",
                };
                write!(f, "PostgreSQL decision read {reason} {stage}")
            }
            Self::Statement(_) => f.write_str("PostgreSQL decision statement failed"),
        }
    }
}

impl Error for PgDecisionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Arguments(failure) | Self::Acquisition(failure) | Self::Statement(failure) => {
                Some(failure)
            }
            Self::StatementCacheDisabled
            | Self::NoCommand
            | Self::MultipleRows
            | Self::Interrupted { .. } => None,
        }
    }
}
