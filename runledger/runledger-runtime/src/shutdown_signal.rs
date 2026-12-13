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

/// Supervised shutdown signal. Use [`Self::unix_termination`] for SIGINT and SIGTERM or
/// [`Self::ctrl_c`] for Ctrl-C alone. Custom futures must tolerate cancellation.
/// A force-aborted custom signal prevents cleanup.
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
    /// Installs SIGINT and SIGTERM listeners on the current Tokio runtime.
    /// Call right before starting the supervisor; dropping or partial setup failure keeps Tokio's process-wide handlers installed.
    ///
    /// # Errors
    /// Returns the native I/O error if either listener cannot be installed.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with I/O enabled.
    ///
    /// ```no_run
    /// # async fn example(pool: &runledger_postgres::DbPool, registry: runledger_runtime::registry::JobRegistry) -> Result<(), Box<dyn std::error::Error>> {
    /// let signal = runledger_runtime::RuntimeShutdownSignal::unix_termination()?;
    /// let budget = runledger_runtime::RuntimeShutdownBudget::new(
    ///     std::time::Duration::from_secs(30), std::time::Duration::from_secs(5),
    /// )?;
    /// let supervisor = runledger_runtime::Supervisor::builder_from_env(pool)?.with_registry(registry).build()?;
    /// let report = supervisor.run_until_shutdown_report(signal, budget).await;
    /// match report.classify() {
    ///     runledger_runtime::RuntimeSettlement::Clean(clean) => {
    ///         let _permit = clean.into_cleanup_permit();
    ///         pool.close().await;
    ///     }
    ///     runledger_runtime::RuntimeSettlement::StoppedWithFailures(stopped) => {
    ///         let (_permit, failure) = stopped.into_parts();
    ///         pool.close().await;
    ///         return Err(failure.into());
    ///     }
    ///     runledger_runtime::RuntimeSettlement::Unsettled(unsettled) => {
    ///         return Err(unsettled.into_failure().into());
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    pub fn unix_termination() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        Ok(Self::from_runtime_future(
            async move {
                tokio::select! {
                    received = interrupt.recv() => received,
                    received = terminate.recv() => received,
                }
                .ok_or_else(|| std::io::Error::other("Unix termination listener closed"))
            },
            |result| result.err().map(RuntimeShutdownSignalError::new),
        ))
    }

    /// Waits for Ctrl-C on the supervisor's captured runtime and retains setup failures
    /// in the shutdown report. On Unix, enable Tokio's I/O driver for signal handling.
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
