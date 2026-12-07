use std::{
    error::Error,
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::future::BoxFuture;

use crate::shutdown::ShutdownSignal;

mod owner;

pub(crate) const TASK_NAME: &str = "shutdown_signal";

/// Owned, supervised input that triggers runtime shutdown (`ctrl_c`, `fallible`, or
/// `infallible`). Custom futures must be cancellation-safe; force-aborting a custom signal
/// denies cleanup. On Unix, [`Self::ctrl_c`] requires Tokio I/O/signal driver support;
/// contained poll or drop panics are recorded as `shutdown_signal` join failures.
///
/// ```compile_fail
/// use runledger_runtime::RuntimeShutdownSignal;
/// let signal = RuntimeShutdownSignal::infallible(tokio::signal::ctrl_c());
/// ```
#[must_use = "pass the signal to Supervisor::run_until_shutdown_report"]
pub struct RuntimeShutdownSignal {
    task: ShutdownSignalTaskFactory,
}

type SignalTaskFactory =
    Box<dyn FnOnce(ShutdownSignal, Arc<ShutdownSignalTaskState>) -> BoxFuture<'static, ()> + Send>;

enum ShutdownSignalTaskFactory {
    RuntimeAuthored(SignalTaskFactory),
    ApplicationSupplied(SignalTaskFactory),
}

pub(crate) enum ShutdownSignalTask {
    RuntimeAuthored {
        future: BoxFuture<'static, ()>,
        state: Arc<ShutdownSignalTaskState>,
    },
    ApplicationSupplied {
        future: BoxFuture<'static, ()>,
        state: Arc<ShutdownSignalTaskState>,
    },
}

pub(crate) struct ShutdownSignalTaskState {
    initiating: AtomicBool,
}

pub(crate) enum SignalTrigger {
    Output(Option<RuntimeShutdownSignalError>),
    PollPanicked {
        id: tokio::task::Id,
        message: String,
    },
}

impl ShutdownSignalTaskState {
    fn new() -> Self {
        Self {
            initiating: AtomicBool::new(false),
        }
    }

    pub(crate) fn mark_initiating(&self) {
        self.initiating.store(true, Ordering::Release);
    }

    pub(crate) fn is_initiating(&self) -> bool {
        self.initiating.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn initiating_for_tests() -> Self {
        let state = Self::new();
        state.mark_initiating();
        state
    }

    #[cfg(test)]
    pub(crate) fn pending_for_tests() -> Self {
        Self::new()
    }
}

impl RuntimeShutdownSignal {
    /// Waits for Ctrl-C, retaining setup errors in the shutdown report. On Unix, the
    /// supervisor's captured Tokio runtime must have I/O (or all) drivers enabled.
    pub fn ctrl_c() -> Self {
        Self::from_runtime_future(tokio::signal::ctrl_c(), |result| {
            result.err().map(RuntimeShutdownSignalError::new)
        })
    }

    pub fn pending() -> Self {
        Self::from_runtime_future(std::future::pending(), |()| None)
    }

    pub fn fallible<F, E>(future: F) -> Self
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: Error + Send + Sync + 'static,
    {
        Self::from_application_future(future, |result| {
            result.err().map(RuntimeShutdownSignalError::new)
        })
    }

    pub fn infallible<F>(future: F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Self::from_application_future(future, |()| None)
    }

    fn from_runtime_future<F, T>(
        future: F,
        error: impl FnOnce(T) -> Option<RuntimeShutdownSignalError> + Send + 'static,
    ) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self {
            task: ShutdownSignalTaskFactory::RuntimeAuthored(Self::task_factory(future, error)),
        }
    }

    fn from_application_future<F, T>(
        future: F,
        error: impl FnOnce(T) -> Option<RuntimeShutdownSignalError> + Send + 'static,
    ) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self {
            task: ShutdownSignalTaskFactory::ApplicationSupplied(Self::task_factory(future, error)),
        }
    }

    fn task_factory<F, T>(
        future: F,
        error: impl FnOnce(T) -> Option<RuntimeShutdownSignalError> + Send + 'static,
    ) -> SignalTaskFactory
    where
        F: Future<Output = T> + Send + 'static,
    {
        // Acquire the application future once, before either the factory or the
        // spawned task can be dropped. No later path owns an unguarded F.
        let future = owner::SignalFuture::new(future);
        Box::new(move |shutdown, state| {
            let future = future.supervise(shutdown.clone(), state, error);
            Box::pin(async move {
                let mut future = Box::pin(future);
                tokio::select! {
                    biased;
                    () = shutdown.requested() => {},
                    () = future.as_mut() => {},
                }
                drop(future);
            })
        })
    }

    pub(crate) fn into_task(self, shutdown: ShutdownSignal) -> ShutdownSignalTask {
        let state = Arc::new(ShutdownSignalTaskState::new());
        match self.task {
            ShutdownSignalTaskFactory::RuntimeAuthored(task) => {
                ShutdownSignalTask::RuntimeAuthored {
                    future: task(shutdown, Arc::clone(&state)),
                    state,
                }
            }
            ShutdownSignalTaskFactory::ApplicationSupplied(task) => {
                ShutdownSignalTask::ApplicationSupplied {
                    future: task(shutdown, Arc::clone(&state)),
                    state,
                }
            }
        }
    }
}

/// Signal polling and/or destruction panics observed on one signal future.
/// Formatting redacts panic messages; access fields directly to inspect them.
#[derive(Clone)]
pub enum RuntimeShutdownSignalPanic {
    Poll {
        message: String,
    },
    Destruction {
        message: String,
    },
    PollAndDestruction {
        poll_message: String,
        destruction_message: String,
    },
}

impl fmt::Debug for RuntimeShutdownSignalPanic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Poll { .. } => "Poll",
            Self::Destruction { .. } => "Destruction",
            Self::PollAndDestruction { .. } => "PollAndDestruction",
        })
    }
}

/// A returned signal error. Formatting redacts application-provided contents;
/// use [`Error::source`] to explicitly inspect the original typed error.
#[derive(Clone)]
pub struct RuntimeShutdownSignalError(Arc<dyn Error + Send + Sync>);

impl RuntimeShutdownSignalError {
    pub(crate) fn new(error: impl Error + Send + Sync + 'static) -> Self {
        Self(Arc::new(error))
    }
}

impl fmt::Display for RuntimeShutdownSignalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("shutdown signal failed")
    }
}

impl fmt::Debug for RuntimeShutdownSignalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RuntimeShutdownSignalError")
    }
}

impl Error for RuntimeShutdownSignalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}
