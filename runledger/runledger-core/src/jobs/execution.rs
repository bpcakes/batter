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

/// How an inner callback future was interrupted while its handler continued and returned.
/// Adapters report via [`JobExecution::record_contained_interruption`]; use
/// [`Self::Panicked`] if destruction panicked after return, and omit unstarted callbacks.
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

/// Runtime services for one exact handler execution.
/// Implementations must bind writes to the live lease, return only after commit, and share
/// the handler timeout clock/deadline without extending it on progress writes.
#[async_trait]
pub trait JobExecutionServices: Send + Sync {
    fn deadline(&self) -> Instant;
    fn remaining_budget(&self) -> Duration;
    async fn persist_progress(
        &self,
        update: JobExecutionUpdate<'_>,
    ) -> Result<(), JobExecutionError>;

    /// Observation of this invocation's exit when runtime-owned (default `None`).
    /// Implementors using [`super::JobInvocationOwner`] must settle it before persisting
    /// outcomes; callers invoking [`crate::jobs::JobInvocationOwner::end`] must assert empty
    /// [`crate::jobs::JobInvocationHookPanics`].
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
    fn invocation(&self) -> Option<JobInvocation> {
        None
    }

    /// Record a callback interruption contained by the handler (default discards it).
    /// Runtimes tracking this must retain it before outcome persistence; implementations may
    /// be called inside a poll, so they must return promptly without panicking, I/O, or waiting.
    fn record_contained_interruption(&self, _interruption: JobCallbackInterruption) {}
}

/// Borrowed runtime services for the current handler invocation.
/// Progress writes never mutate the pre-run checkpoint snapshot and cannot cancel prior
/// external effects; the runtime still enforces timeouts and lease loss.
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

    /// Authoritative monotonic handler deadline, including time awaiting progress writes.
    /// Results observed at or after this instant time out; committed checkpoints and external
    /// effects are not undone.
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

    /// Owned, cloneable exit observation for this invocation, or `None` if unowned.
    /// Ends when the invocation exits for any reason (not merely when shutdown stops new claims),
    /// and cannot itself end the invocation.
    #[must_use]
    pub fn invocation(&self) -> Option<JobInvocation> {
        self.services.invocation()
    }

    /// Records a contained callback interruption without altering the job outcome.
    /// Disqualifies supervisor dependency cleanup. Report each callback once using its first
    /// cause, or [`JobCallbackInterruption::Panicked`] if dropping a returned callback panics.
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

    /// Awaits an atomic, lease-fenced commit of progress and checkpoint.
    /// Omitted fields retain prior values; JSON null stores a null checkpoint. An error or
    /// cancellation does not prove the write was rolled back.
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
