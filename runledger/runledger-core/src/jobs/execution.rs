use std::time::{Duration, Instant};

use async_trait::async_trait;
use batter_core::{DiagnosticCause, RedactedDiagnostic};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{
    JobContext, JobFailure, JobInvocation, JobProgressValidationError, validate_job_progress,
};

/// An atomic ordinary-progress/checkpoint update. Omitted fields retain their
/// durable values. This cannot change job stage, lease identity, or final output.
#[derive(Debug, Default, Clone, Copy)]
pub struct JobExecutionUpdate<'a> {
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum JobExecutionError {
    LeaseLost,
    DeadlineElapsed,
    PersistenceFailed,
    InvalidProgress(JobProgressValidationError),
    InvalidCheckpoint(serde_json::Error),
}

impl std::fmt::Display for JobExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeaseLost => f.write_str("Job lease ownership was lost."),
            Self::DeadlineElapsed => f.write_str("Job execution deadline elapsed."),
            Self::PersistenceFailed => f.write_str("Job progress commit was not acknowledged."),
            Self::InvalidProgress(error) => error.fmt(f),
            Self::InvalidCheckpoint(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for JobExecutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidProgress(error) => Some(error),
            Self::InvalidCheckpoint(error) => Some(error),
            _ => None,
        }
    }
}

impl JobExecutionError {
    const fn labels(&self) -> (&'static str, &'static str) {
        match self {
            Self::LeaseLost => ("job.lease_owner_mismatch", "job lease ownership was lost"),
            Self::DeadlineElapsed => ("job.timeout_exceeded", "job execution deadline elapsed"),
            Self::PersistenceFailed => (
                "job.progress_persist_failed",
                "job progress commit was not acknowledged",
            ),
            Self::InvalidProgress(_) => ("job.invalid_progress", "job progress values are invalid"),
            Self::InvalidCheckpoint(_) => (
                "job.invalid_checkpoint",
                "job checkpoint serialization failed",
            ),
        }
    }
}

/// Emits the same codes as the [`JobFailure`] conversion with fixed summaries,
/// omitting checkpoint JSON errors and progress counts.
impl RedactedDiagnostic for JobExecutionError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let (code, summary) = self.labels();
        DiagnosticCause::new(code, summary)
    }
}

impl From<JobExecutionError> for JobFailure {
    fn from(error: JobExecutionError) -> Self {
        let (code, _) = error.labels();
        let message = error.to_string();
        match error {
            JobExecutionError::LeaseLost => Self::lease_expired(code, message),
            JobExecutionError::DeadlineElapsed => Self::timeout(code, message),
            JobExecutionError::PersistenceFailed => Self::retryable(code, message),
            JobExecutionError::InvalidProgress(_) | JobExecutionError::InvalidCheckpoint(_) => {
                Self::terminal(code, message)
            }
        }
    }
}

/// How a callback future that a handler drove was interrupted while the
/// handler itself went on to return.
///
/// A handler adapter that runs application callbacks under its own panic
/// boundary or deadline can return an ordinary result after one of them was
/// interrupted. The runtime cannot see that from the returned result, so the
/// adapter reports it through [`JobExecution::record_contained_interruption`].
/// A callback that returns, even late or with an error, and whose future is
/// destroyed without panic needs no report. A panic during destruction after
/// return is [`Self::Panicked`]. A callback that never started needs no report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobCallbackInterruption {
    /// Constructing, polling or destroying the callback future panicked.
    Panicked,
    /// The callback future was destroyed while pending because its deadline
    /// elapsed.
    TimedOut,
    /// The callback future was destroyed while pending because it was
    /// cancelled.
    Cancelled,
}

/// Runtime implementation of services for one exact execution.
///
/// Custom runtimes must bind writes to the context's live lease, return success
/// only after commit, and use the same deadline and clock as handler timeout
/// enforcement. Implementations must not extend that deadline on progress writes.
#[async_trait]
pub trait JobExecutionServices: Send + Sync {
    fn deadline(&self) -> Instant;
    fn remaining_budget(&self) -> Duration;
    async fn persist_progress(
        &self,
        update: JobExecutionUpdate<'_>,
    ) -> Result<(), JobExecutionError>;

    /// Observation of this exact invocation's exit, when this runtime owns it.
    ///
    /// The default returns `None`: the runtime makes no exit claim, and a
    /// consumer that needs one must reject the execution rather than treat it
    /// as never ending. To opt in, create one [`super::JobInvocationOwner`] for
    /// each handler invocation, return its observation here, and end or drop
    /// the owner when that invocation exits on every path, including task abort,
    /// before persisting the handler's outcome:
    ///
    /// ```
    /// use runledger_core::jobs::{
    ///     JobExecutionError, JobExecutionServices, JobExecutionUpdate, JobInvocation,
    ///     JobInvocationOwner,
    /// };
    /// use std::time::{Duration, Instant};
    ///
    /// struct Services {
    ///     deadline: Instant,
    ///     // Created for this invocation; dropping the services ends it.
    ///     invocation: JobInvocationOwner,
    /// }
    ///
    /// #[async_trait::async_trait]
    /// impl JobExecutionServices for Services {
    ///     fn deadline(&self) -> Instant {
    ///         self.deadline
    ///     }
    ///     fn remaining_budget(&self) -> Duration {
    ///         self.deadline.saturating_duration_since(Instant::now())
    ///     }
    ///     async fn persist_progress(
    ///         &self,
    ///         _: JobExecutionUpdate<'_>,
    ///     ) -> Result<(), JobExecutionError> {
    ///         Ok(())
    ///     }
    ///     fn invocation(&self) -> Option<JobInvocation> {
    ///         Some(self.invocation.invocation())
    ///     }
    /// }
    /// ```
    ///
    /// A test that drives a handler through such services ends the invocation
    /// itself once the handler returns: [`crate::jobs::JobInvocationOwner::end`]
    /// returns [`crate::jobs::JobInvocationHookPanics`], which is `#[must_use]`,
    /// so assert that it is
    /// empty rather than dropping it.
    fn invocation(&self) -> Option<JobInvocation> {
        None
    }

    /// Retain a callback interruption that the handler contained.
    ///
    /// The default discards it: the runtime keeps no callback-interruption
    /// history. A runtime that decides dependency cleanup from such history
    /// must retain each report exactly as it retains an interruption of the
    /// handler itself, before it persists the handler's outcome. The handler
    /// calls this synchronously, possibly from inside a poll, so an
    /// implementation must return promptly and must not panic: a short
    /// critical section is fine, but waiting on other work or I/O is not.
    fn record_contained_interruption(&self, _interruption: JobCallbackInterruption) {}
}

/// Borrowed services for the current handler invocation.
///
/// The checkpoint is the resume snapshot captured before handler execution.
/// Successful writes become visible to subsequent runs and dead-letter hooks;
/// they do not mutate this snapshot. The borrow prevents carrying this handle
/// into a detached task beyond the runtime-owned execution.
///
/// The runtime still enforces timeout and lease loss. These services cannot
/// cancel external effects already issued by a handler.
///
/// ```compile_fail,E0521
/// fn escape(execution: runledger_core::jobs::JobExecution<'_>) {
///     std::thread::spawn(move || {
///         let _ = execution.deadline();
///     });
/// }
/// ```
#[derive(Clone, Copy)]
pub struct JobExecution<'a> {
    context: &'a JobContext,
    services: &'a dyn JobExecutionServices,
}

impl<'a> JobExecution<'a> {
    #[must_use]
    pub fn new(context: &'a JobContext, services: &'a dyn JobExecutionServices) -> Self {
        Self { context, services }
    }

    #[must_use]
    pub fn context(&self) -> &JobContext {
        self.context
    }

    /// The authoritative monotonic handler deadline, including time spent
    /// awaiting progress writes. Completion persistence occurs after execution.
    /// The Runledger worker accepts a handler result only when observed strictly
    /// before this instant. At or after it, timeout takes precedence over success
    /// and continuation, even when the handler and timer become ready together.
    /// Committed checkpoints and external effects are not undone by timeout.
    #[must_use]
    pub fn deadline(&self) -> Instant {
        self.services.deadline()
    }

    #[must_use]
    pub fn remaining_budget(&self) -> Duration {
        self.services.remaining_budget()
    }

    /// Time available for application work after reserving time inside the
    /// handler for its final checkpoint or cleanup. Saturates at zero.
    #[must_use]
    pub fn remaining_work_budget(&self, reserve: Duration) -> Duration {
        self.remaining_budget().saturating_sub(reserve)
    }

    /// Observation of this invocation's exit, or `None` when the services make
    /// no exit claim (the trait default). The Runledger worker always returns
    /// one. It ends when the invocation exits for any reason, including runtime
    /// abandonment, and not when shutdown merely stops new claims. It is owned
    /// and cloneable, unlike this borrowed handle, but cannot end the invocation.
    #[must_use]
    pub fn invocation(&self) -> Option<JobInvocation> {
        self.services.invocation()
    }

    /// Report that this handler contained an interruption of a callback
    /// future it drove, instead of letting it end the invocation.
    ///
    /// The Runledger worker records each report as an interruption of the job
    /// handler, exactly as it records a handler panic or timeout, before it
    /// persists the handler's outcome. The report never changes that outcome.
    /// Under a supervisor it stays in that supervisor's own shutdown evidence
    /// and disqualifies conservative dependency cleanup when that supervisor's
    /// stop is classified, because the destroyed callback may have left
    /// detached tasks using shared dependencies. A Batter process that
    /// registered the supervisor therefore skips its dependency cleanup. Other
    /// supervisors' classifications are unaffected, and the standalone worker
    /// loop keeps no such history: it discards reports, as it discards handler
    /// panics and timeouts. Reporting only removes cleanup authority and never
    /// grants it, so an unnecessary report costs cleanup, not safety.
    ///
    /// Reports cover the callback futures a handler adapter drives on the
    /// application's behalf, such as the phases of a phased-job adapter, and
    /// that adapter makes them. An interruption the application contains inside
    /// its own callback, such as an operation, retry attempt or timeout that
    /// destroys a sub-future and lets the callback return, is part of that
    /// callback's returned result: it is reported only if the application calls
    /// this itself.
    ///
    /// Report each interrupted callback once, using the first cause that
    /// interrupted it. If a timeout or cancellation ends a pending callback
    /// and destroying its future also panics, report the timeout or cancellation.
    /// If the callback returned `Ok` or `Err`, even late, report
    /// [`JobCallbackInterruption::Panicked`] only if destroying its future panics.
    /// This rule applies regardless of the handler's own return value. The
    /// borrow ends with the invocation, so every report precedes persistence.
    ///
    /// ```
    /// use runledger_core::jobs::{
    ///     JobCallbackInterruption, JobCompletion, JobExecution, JobExecutionHandler, JobFailure,
    ///     JobType,
    /// };
    /// use runledger_core::prelude::async_trait;
    /// use serde_json::Value;
    ///
    /// // Contains a panicking callback instead of letting it end the handler.
    /// struct Contained;
    ///
    /// #[async_trait]
    /// impl JobExecutionHandler for Contained {
    ///     fn job_type(&self) -> JobType<'static> {
    ///         JobType::new("example.contained")
    ///     }
    ///
    ///     async fn execute(
    ///         &self,
    ///         execution: JobExecution<'_>,
    ///         _payload: Value,
    ///     ) -> Result<JobCompletion, JobFailure> {
    ///         let callback = std::panic::catch_unwind(|| -> u32 { panic!("callback failed") });
    ///         if callback.is_err() {
    ///             execution.record_contained_interruption(JobCallbackInterruption::Panicked);
    ///             return Err(JobFailure::terminal("example.callback", "Callback failed."));
    ///         }
    ///         Ok(JobCompletion::success())
    ///     }
    /// }
    /// # let _ = Contained;
    /// ```
    pub fn record_contained_interruption(&self, interruption: JobCallbackInterruption) {
        self.services.record_contained_interruption(interruption);
    }

    #[must_use]
    pub fn checkpoint_value(&self) -> Option<&Value> {
        self.context.checkpoint.as_ref()
    }

    pub fn checkpoint<T: DeserializeOwned>(&self) -> Result<Option<T>, serde_json::Error> {
        self.checkpoint_value()
            .cloned()
            .map(serde_json::from_value)
            .transpose()
    }

    /// Awaits an atomic, lease-fenced commit of ordinary progress and checkpoint.
    ///
    /// Ok means the transaction committed. An error or cancellation does not
    /// prove a write was absent: the connection can fail after the server commits.
    /// Omitted fields retain existing values; a JSON null checkpoint is a value.
    /// The application must make replay of external effects safe independently.
    pub async fn persist_progress(
        &self,
        update: JobExecutionUpdate<'_>,
    ) -> Result<(), JobExecutionError> {
        validate_job_progress(update.progress_done, update.progress_total)
            .map_err(JobExecutionError::InvalidProgress)?;
        self.services.persist_progress(update).await
    }

    pub async fn save_checkpoint<T: Serialize + Sync + ?Sized>(
        &self,
        checkpoint: &T,
    ) -> Result<(), JobExecutionError> {
        let checkpoint =
            serde_json::to_value(checkpoint).map_err(JobExecutionError::InvalidCheckpoint)?;
        self.persist_progress(JobExecutionUpdate {
            checkpoint: Some(&checkpoint),
            ..Default::default()
        })
        .await
    }
}
