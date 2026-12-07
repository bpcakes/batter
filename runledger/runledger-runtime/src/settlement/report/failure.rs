use std::{fmt, num::NonZeroUsize, sync::Arc};

use tokio::task::JoinError;

use crate::RuntimeShutdownSignalError;
use crate::config::JobsConfigValidationError;

/// Primary failure reason retained in a `RuntimeShutdownReport` for logs and exit codes; use
/// `RuntimeShutdownReport::classify` to authorize cleanup. `Debug`, `Display`, and
/// `Error::source` omit `JoinError` panic payloads for `LoopJoin` and `DescendantJoin`;
/// match the variant's `source` field explicitly to inspect them.
#[derive(Clone)]
pub enum RuntimeShutdownFailure {
    Signal {
        source: RuntimeShutdownSignalError,
    },
    /// The external stop input panicked while it was polled or destroyed.
    /// Detailed, redacted-by-default evidence remains on the report.
    SignalPanicked,
    LoopExitedUnexpectedly {
        task: &'static str,
    },
    LoopInvalidConfig {
        task: &'static str,
        source: JobsConfigValidationError,
    },
    /// A supervised loop panicked or failed to join. `source` is reachable only
    /// by matching this variant, not through `Error::source`.
    LoopJoin {
        task: &'static str,
        source: Arc<JoinError>,
    },
    /// A native-owned descendant panicked or was cancelled unexpectedly; inspect `source` by
    /// matching this variant rather than via `Error::source`.
    DescendantJoin {
        task: &'static str,
        source: Arc<JoinError>,
    },
    CallbackInterrupted {
        callback: &'static str,
    },
    /// Callbacks were interrupted before stopping began. This count never
    /// expires and permanently disqualifies cooperative cleanup.
    EarlierCallbackInterruptions {
        count: u64,
    },
    GracefulTimeout,
    AbortTimeout {
        unjoined: NonZeroUsize,
    },
    /// Shutdown budget could not form an instant when stop began, so no settlement time was
    /// allowed; see `RuntimeShutdownReport::deadline_error` for the rejected allowance.
    UnrepresentableDeadline,
    /// The settlement owner ended before establishing a final join boundary.
    /// Retained evidence is partial and never authorizes dependency cleanup.
    SettlementInterrupted,
}

impl fmt::Display for RuntimeShutdownFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal { .. } => f.write_str("jobs runtime shutdown signal failed"),
            Self::SignalPanicked => f.write_str("jobs runtime shutdown signal panicked"),
            Self::LoopExitedUnexpectedly { task } => {
                write!(f, "jobs runtime loop `{task}` completed unexpectedly")
            }
            Self::LoopInvalidConfig { task, .. } => {
                write!(
                    f,
                    "jobs runtime loop `{task}` rejected invalid configuration"
                )
            }
            Self::LoopJoin { task, .. } => write!(f, "failed joining jobs runtime loop `{task}`"),
            Self::DescendantJoin { task, .. } => {
                write!(f, "failed joining jobs runtime descendant `{task}`")
            }
            Self::CallbackInterrupted { callback } => write!(
                f,
                "jobs runtime callback `{callback}` was interrupted while stopping"
            ),
            Self::EarlierCallbackInterruptions { count } => write!(
                f,
                "jobs runtime observed {count} callback interruption(s) before stopping began"
            ),
            Self::GracefulTimeout => {
                f.write_str("jobs runtime native work did not settle within the graceful allowance")
            }
            Self::AbortTimeout { unjoined } => write!(
                f,
                "jobs runtime tasks did not settle within the abort allowance ({unjoined} task(s) unjoined)"
            ),
            Self::UnrepresentableDeadline => {
                f.write_str("jobs runtime shutdown budget could not be represented as a deadline")
            }
            Self::SettlementInterrupted => {
                f.write_str("jobs runtime settlement owner ended before completing observation")
            }
        }
    }
}

impl std::error::Error for RuntimeShutdownFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Signal { source } => Some(source),
            Self::LoopInvalidConfig { source, .. } => Some(source),
            // A join error's Display and Debug print its panic payload.
            Self::LoopJoin { .. } | Self::DescendantJoin { .. } => None,
            Self::SignalPanicked
            | Self::LoopExitedUnexpectedly { .. }
            | Self::CallbackInterrupted { .. }
            | Self::EarlierCallbackInterruptions { .. }
            | Self::GracefulTimeout
            | Self::AbortTimeout { .. }
            | Self::UnrepresentableDeadline
            | Self::SettlementInterrupted => None,
        }
    }
}

impl fmt::Debug for RuntimeShutdownFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal { source } => f.debug_struct("Signal").field("source", source).finish(),
            Self::SignalPanicked => f.write_str("SignalPanicked"),
            Self::LoopExitedUnexpectedly { task } => f
                .debug_struct("LoopExitedUnexpectedly")
                .field("task", task)
                .finish(),
            Self::LoopInvalidConfig { task, source } => f
                .debug_struct("LoopInvalidConfig")
                .field("task", task)
                .field("source", source)
                .finish(),
            Self::LoopJoin { task, source } => f
                .debug_struct("LoopJoin")
                .field("task", task)
                .field("cancelled", &source.is_cancelled())
                .field("panicked", &source.is_panic())
                .finish(),
            Self::DescendantJoin { task, source } => f
                .debug_struct("DescendantJoin")
                .field("task", task)
                .field("cancelled", &source.is_cancelled())
                .field("panicked", &source.is_panic())
                .finish(),
            Self::CallbackInterrupted { callback } => f
                .debug_struct("CallbackInterrupted")
                .field("callback", callback)
                .finish(),
            Self::EarlierCallbackInterruptions { count } => f
                .debug_struct("EarlierCallbackInterruptions")
                .field("count", count)
                .finish(),
            Self::GracefulTimeout => f.write_str("GracefulTimeout"),
            Self::AbortTimeout { unjoined } => f
                .debug_struct("AbortTimeout")
                .field("unjoined", unjoined)
                .finish(),
            Self::UnrepresentableDeadline => f.write_str("UnrepresentableDeadline"),
            Self::SettlementInterrupted => f.write_str("SettlementInterrupted"),
        }
    }
}

#[cfg(test)]
mod tests;
