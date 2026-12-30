use super::ApplicationError;
use crate::{
    PanicPayload, cleanup::CleanupReport, lifecycle::SignalRegistrationError,
    operation::Interruption,
};
use std::{error::Error, fmt, sync::Arc};
use tokio::task::JoinError;

/// Failure envelope for protected startup; `Debug` and `Display` are redacted.
/// Implements `std::error::Error` when `E` does and for [`ApplicationError`].
#[non_exhaustive]
pub enum InitializationError<E> {
    /// Original application initialization failure.
    Application(E),
    /// Unix signal installation or reserved-component registration failed.
    Signals(SignalRegistrationError),
    /// More than one signal policy was selected for one startup specification.
    SignalPolicyAlreadySelected,
}

impl<E> fmt::Display for InitializationError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Application(_) => "application initialization failed",
            Self::Signals(_) => "startup signal initialization failed",
            Self::SignalPolicyAlreadySelected => "startup signal policy was already selected",
        })
    }
}
impl<E> fmt::Debug for InitializationError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl<E: Error + 'static> Error for InitializationError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Application(error) => Some(error),
            Self::Signals(error) => Some(error),
            Self::SignalPolicyAlreadySelected => None,
        }
    }
}
// Coherent beside the generic impl only because the local `ApplicationError`
// does not implement `Error`; `BoxError` itself could not be given this impl.
impl Error for InitializationError<ApplicationError> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Application(error) => Some(error.get_ref()),
            Self::Signals(error) => Some(error),
            Self::SignalPolicyAlreadySelected => None,
        }
    }
}

/// Why owned initialization did not reach its running-driver handoff.
pub enum StartupCause<E> {
    /// Original application failure.
    Failed(E),
    /// Initialization deadline or cancellation; external effects may be unknown.
    Interrupted(Interruption),
    /// Process drain was requested before startup completed.
    Draining,
    /// An initializer construction or polling panic, with its original payload.
    Panicked(PanicPayload),
    /// Initializer returned `Ok`, then its future destructor panicked.
    /// Payload is in `StartupFailure::destruction_panic`; typed output was destroyed.
    DestructionPanicked,
}

impl<E> fmt::Debug for StartupCause<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Failed(_) => "initializer failed",
            Self::Interrupted(_) => "initializer interrupted",
            Self::Draining => "startup drained",
            Self::Panicked(_) => "initializer panicked",
            Self::DestructionPanicked => "initializer destruction panicked",
        })
    }
}

/// Failed startup and cleanup outcomes retained independently of waiters.
/// `Debug` and `Display` redact application, cleanup, and panic payloads.
pub struct StartupFailure<E> {
    /// Last validated application stage.
    pub stage: &'static str,
    /// Original application failure or explicit lifecycle interruption.
    pub cause: StartupCause<E>,
    /// Panic captured while destroying the initializer future or its unused typed output.
    /// If both panic, the future's payload is kept and non-string output panic payloads are
    /// leaked rather than dropped before cleanup.
    pub destruction_panic: Option<PanicPayload>,
    /// All explicitly driven finalizer outcomes.
    pub cleanup: CleanupReport,
}

impl<E> fmt::Display for StartupFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "startup failed at {}; {}", self.stage, self.cleanup)
    }
}
impl<E> fmt::Debug for StartupFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl<E: Error + 'static> Error for StartupFailure<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.cause {
            StartupCause::Failed(error) => Some(error),
            _ => None,
        }
    }
}

/// Startup failure versus an unexpected coordinator failure without a report.
///
/// Implements `std::error::Error` when `E: std::error::Error + 'static`, including
/// `StartupError<InitializationError<ApplicationError>>`. When an initializer needs `?`
/// across heterogeneous error types and the caller propagates `finish().await?` into
/// `BoxError`, return `Result<_, ApplicationError>` rather than `Result<_, BoxError>`.
pub enum StartupError<E> {
    /// Explicitly driven startup cleanup and retained original causes.
    Failed(Arc<StartupFailure<E>>),
    /// The coordinator terminated without publishing a cleanup report.
    Coordinator(Arc<JoinError>),
}

impl<E> Clone for StartupError<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Failed(error) => Self::Failed(error.clone()),
            Self::Coordinator(error) => Self::Coordinator(error.clone()),
        }
    }
}
impl<E> fmt::Display for StartupError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => fmt::Display::fmt(error, f),
            Self::Coordinator(_) => f.write_str("startup coordinator terminated without a report"),
        }
    }
}
impl<E> fmt::Debug for StartupError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl<E: Error + 'static> Error for StartupError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Failed(error) => Some(&**error),
            Self::Coordinator(error) => Some(&**error),
        }
    }
}
