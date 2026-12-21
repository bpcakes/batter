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
    /// Stopped before statement dispatch (during acquisition or checkout handoff); the server
    /// never received or ran the statement.
    Acquisition,
    /// Stopped after statement dispatch before observing a result; the server may have received,
    /// run, or committed the statement.
    Statement,
}

/// Exhaustive failure state for a decision read; no variant authorizes a retry.
/// `Debug`/`Display` redact native causes; [`SqlxFailure`] and [`Error::source`] keep them.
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
    /// Bind encoding failed (e.g., parameter count or size limit exceeded) before connection
    /// acquisition; nothing was sent.
    Arguments(SqlxFailure),
    /// Pool acquisition failed (closed pool, refused login, or timeout); nothing was sent.
    Acquisition(SqlxFailure),
    /// The verified session has no prepared statement cache; nothing was sent and the
    /// connection was retired.
    StatementCacheDisabled,
    /// Statement text contained no SQL command (`EmptyQueryResponse`); nothing ran, and an empty
    /// result is withheld.
    NoCommand,
    /// A single-row decision returned more than one row; the connection retired without
    /// decoding, and any server write committed.
    MultipleRows,
    /// Cancellation or the deadline stopped the read before it observed a result.
    Interrupted {
        /// Which of the two stopped it.
        reason: Interruption,
        /// Whether SQLx could have sent the statement.
        stage: PgDecisionStage,
    },
    /// SQLx or mapper failure after connection acquisition (prepare, send, read, or decode).
    /// Outcome is unknown: the cause does not prove whether a write ran or committed.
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
