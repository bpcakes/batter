//! Worker-free test driver for single job handler invocations (`test-support` feature).
//! [`HandlerInvocation`] dispatches via [`JobHandler::execute_with_services`] with real
//! [`JobExecution`] services and returns [`HandlerExit`] without durable retry scheduling.

use batter_core::{ConfigurationError, operation::RootDeadline};
use runledger_core::jobs::{
    JobCallbackInterruption, JobCompletion, JobContext, JobExecution, JobExecutionError,
    JobExecutionServices, JobExecutionUpdate, JobFailure, JobHandler, JobInvocation,
    JobInvocationHookPanics, JobInvocationOwner, JobProgressValidationError, validate_job_progress,
};
use runledger_core::prelude::async_trait;
use serde_json::Value;
use std::{
    any::Any,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    sync::{Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

const WORKER_ID: &str = "test-support";

/// Test declaration for one job invocation with a budget, context, and retained progress.
/// [`Self::execute`] dispatches via [`JobHandler::execute_with_services`], enforces the
/// deadline, drops the handler future before ending the invocation, and surfaces panics.
///
/// ```
/// use runledger_core::jobs::{
///     JobCompletion, JobExecutionError, JobFailure, JobType,
/// };
/// use runledger_core::prelude::async_trait;
/// use batter_runledger::test_support::{HandlerExit, HandlerInvocation};
/// use batter_runledger::{
///     JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler,
/// };
/// use serde_json::Value;
/// use std::time::Duration;
///
/// struct Count;
/// #[async_trait]
/// impl PhasedJobHandler for Count {
///     type Output = u64;
///     type Error = JobExecutionError;
///     fn job_type(&self) -> JobType<'static> { JobType::new("example.count") }
///     async fn work(&self, scope: JobWork<'_>, _: Value) -> Result<u64, Self::Error> {
///         scope.execution().save_checkpoint(&1_u64).await?;
///         Ok(2)
///     }
///     async fn finalize(&self, scope: JobFinalization<'_, u64, Self::Error>)
///         -> Result<JobCompletion, Self::Error> {
///         if let Ok(count) = scope.work().classify() {
///             scope.execution().save_checkpoint(count).await?;
///         }
///         Ok(JobCompletion::success())
///     }
///     fn failed(&self, _: PhasedJobFailure<u64, Self::Error>) -> JobFailure {
///         // This example chooses terminal policy for every failed invocation.
///         JobFailure::terminal("example.count_failed", "Count phases failed.")
///     }
/// }
/// # tokio::runtime::Builder::new_current_thread().enable_time().build()?.block_on(async {
/// let handler = PhasedJob::new(Count, Duration::from_millis(300))?;
/// let run = HandlerInvocation::new(Duration::from_secs(5))?
///     .execute(&handler, serde_json::json!({})).await;
/// assert!(matches!(run.exit, HandlerExit::Returned(Ok(_))));
/// assert_eq!(run.persisted.checkpoint, Some(serde_json::json!(2)));
/// assert!(run.exit_hook_panics.is_empty());
/// // Both phase futures returned and were destroyed without panic.
/// assert!(run.contained_interruptions.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(()) })?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// ```compile_fail,E0616
/// fn cannot_reach_the_owner(invocation: batter_runledger::test_support::HandlerInvocation) {
///     let _ = invocation.budget;
/// }
/// ```
#[derive(Debug)]
#[must_use = "a declared invocation runs nothing until it is executed"]
pub struct HandlerInvocation {
    budget: Duration,
    context: JobContext,
    progress_done: Option<i64>,
    progress_total: Option<i64>,
}

impl HandlerInvocation {
    /// Declare an invocation whose deadline starts `budget` after [`Self::execute`] is polled.
    /// Rejects zero budgets and durations longer than one year.
    pub fn new(budget: Duration) -> Result<Self, ConfigurationError> {
        Self::for_context(
            budget,
            JobContext {
                job_id: Uuid::now_v7(),
                run_number: 1,
                attempt: 1,
                organization_id: None,
                worker_id: WORKER_ID.to_owned(),
                checkpoint: None,
            },
        )
    }

    /// Declare an invocation with a specific claimed `context` and `budget`.
    /// Rejects invalid budgets (like [`Self::new`]) and non-positive run or attempt numbers.
    ///
    /// ```
    /// use batter_runledger::test_support::{HandlerExit, HandlerInvocation};
    /// use runledger_core::jobs::{
    ///     JobCompletion, JobContext, JobExecution, JobExecutionHandler, JobFailure, JobType,
    /// };
    /// use runledger_core::prelude::async_trait;
    /// use serde_json::{Value, json};
    /// use std::time::Duration;
    /// use uuid::Uuid;
    ///
    /// // Works only for the organization that owns the job, and reports the attempt.
    /// struct Owned;
    ///
    /// #[async_trait]
    /// impl JobExecutionHandler for Owned {
    ///     fn job_type(&self) -> JobType<'static> {
    ///         JobType::new("example.owned")
    ///     }
    ///
    ///     async fn execute(
    ///         &self,
    ///         execution: JobExecution<'_>,
    ///         payload: Value,
    ///     ) -> Result<JobCompletion, JobFailure> {
    ///         let context = execution.context();
    ///         let owner = context.organization_id.map(|owner| owner.to_string());
    ///         if owner.as_deref() != payload.get("owner").and_then(Value::as_str) {
    ///             return Err(JobFailure::terminal("example.foreign", "Not this owner's job."));
    ///         }
    ///         Ok(JobCompletion::with_output(json!({ "attempt": context.attempt })))
    ///     }
    /// }
    ///
    /// # tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build()?.block_on(async {
    /// let owner = Uuid::from_u128(7);
    /// let claimed = JobContext {
    ///     job_id: Uuid::from_u128(1),
    ///     run_number: 1,
    ///     attempt: 2,
    ///     organization_id: Some(owner),
    ///     worker_id: "worker-a".to_owned(),
    ///     checkpoint: None,
    /// };
    /// let handler = Owned.into_job_handler();
    /// let payload = json!({ "owner": owner.to_string() });
    /// let run = HandlerInvocation::for_context(Duration::from_secs(5), claimed.clone())?
    ///     .execute(&handler, payload.clone())
    ///     .await;
    /// let HandlerExit::Returned(Ok(completion)) = run.exit else {
    ///     panic!("owned: {:?}", run.exit);
    /// };
    /// assert_eq!(completion.output(), Some(&json!({ "attempt": 2 })));
    ///
    /// // A declaration from `new` belongs to no organization.
    /// let run = HandlerInvocation::new(Duration::from_secs(5))?
    ///     .execute(&handler, payload)
    ///     .await;
    /// assert!(matches!(
    ///     run.exit,
    ///     HandlerExit::Returned(Err(failure)) if failure.code == "example.foreign"
    /// ));
    ///
    /// // A claimed job's attempts start at 1.
    /// let unclaimed = JobContext { attempt: 0, ..claimed };
    /// assert!(HandlerInvocation::for_context(Duration::from_secs(5), unclaimed).is_err());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// # })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn for_context(budget: Duration, context: JobContext) -> Result<Self, ConfigurationError> {
        RootDeadline::after(budget)?;
        if context.run_number <= 0 {
            return Err(ConfigurationError::Zero("job run number"));
        }
        if context.attempt <= 0 {
            return Err(ConfigurationError::Zero("job attempt"));
        }
        Ok(Self {
            budget,
            context,
            progress_done: None,
            progress_total: None,
        })
    }

    /// Set the initial checkpoint readable via [`JobExecution::checkpoint`] until replaced.
    /// Pair with [`Self::with_progress`] to seed retained row progress.
    ///
    /// ```
    /// use batter_runledger::test_support::{HandlerExit, HandlerInvocation, PersistedProgress};
    /// use runledger_core::jobs::{
    ///     JobCompletion, JobExecution, JobExecutionHandler, JobFailure, JobType,
    /// };
    /// use runledger_core::prelude::async_trait;
    /// use serde_json::{Value, json};
    /// use std::time::Duration;
    ///
    /// // Reports where it would resume and commits nothing.
    /// struct Resume;
    ///
    /// #[async_trait]
    /// impl JobExecutionHandler for Resume {
    ///     fn job_type(&self) -> JobType<'static> {
    ///         JobType::new("example.resume")
    ///     }
    ///
    ///     async fn execute(
    ///         &self,
    ///         execution: JobExecution<'_>,
    ///         _payload: Value,
    ///     ) -> Result<JobCompletion, JobFailure> {
    ///         let resume: Option<Value> = execution.checkpoint().map_err(|_| {
    ///             JobFailure::terminal("example.bad_checkpoint", "Unreadable checkpoint.")
    ///         })?;
    ///         Ok(JobCompletion::with_output(json!({ "resumed_from": resume })))
    ///     }
    /// }
    ///
    /// # tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build()?.block_on(async {
    /// let invocation = HandlerInvocation::new(Duration::from_secs(5))?
    ///     .with_checkpoint(json!({ "cursor": 7 }));
    /// let context = invocation.context();
    /// assert_eq!(context.checkpoint, Some(json!({ "cursor": 7 })));
    /// assert_eq!((context.run_number, context.attempt), (1, 1));
    ///
    /// let run = invocation.execute(&Resume.into_job_handler(), json!({})).await;
    /// let HandlerExit::Returned(Ok(completion)) = run.exit else {
    ///     panic!("resumed: {:?}", run.exit);
    /// };
    /// assert_eq!(
    ///     completion.output(),
    ///     Some(&json!({ "resumed_from": { "cursor": 7 } }))
    /// );
    /// // Nothing was committed, so the declared checkpoint is still the durable one.
    /// assert_eq!(
    ///     run.persisted,
    ///     PersistedProgress {
    ///         progress_done: None,
    ///         progress_total: None,
    ///         checkpoint: Some(json!({ "cursor": 7 })),
    ///     }
    /// );
    /// assert!(run.exit_hook_panics.is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// # })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn with_checkpoint(mut self, checkpoint: Value) -> Self {
        self.context.checkpoint = Some(checkpoint);
        self
    }

    /// Seed retained `progress_done` and `progress_total` to merge with handler writes.
    /// Rejects invalid pairs with the native error; reported in [`HandlerRun::persisted`].
    ///
    /// ```
    /// use batter_runledger::test_support::{HandlerExit, HandlerInvocation};
    /// use runledger_core::jobs::{
    ///     JobCompletion, JobExecution, JobExecutionHandler, JobExecutionUpdate, JobFailure,
    ///     JobProgressValidationError, JobType,
    /// };
    /// use runledger_core::prelude::async_trait;
    /// use serde_json::{Value, json};
    /// use std::time::Duration;
    ///
    /// // Counts on from its checkpoint and reports completed work without a total.
    /// struct CountOn;
    ///
    /// #[async_trait]
    /// impl JobExecutionHandler for CountOn {
    ///     fn job_type(&self) -> JobType<'static> {
    ///         JobType::new("example.count_on")
    ///     }
    ///
    ///     async fn execute(
    ///         &self,
    ///         execution: JobExecution<'_>,
    ///         _payload: Value,
    ///     ) -> Result<JobCompletion, JobFailure> {
    ///         let cursor: Option<i64> = execution.checkpoint().map_err(|_| {
    ///             JobFailure::terminal("example.bad_checkpoint", "Unreadable checkpoint.")
    ///         })?;
    ///         let update = JobExecutionUpdate {
    ///             progress_done: Some(cursor.unwrap_or(0) + 8),
    ///             progress_total: None,
    ///             checkpoint: None,
    ///         };
    ///         execution
    ///             .persist_progress(update)
    ///             .await
    ///             .map_err(|error| JobFailure::terminal("example.progress", error.to_string()))?;
    ///         Ok(JobCompletion::success())
    ///     }
    /// }
    ///
    /// # tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build()?.block_on(async {
    /// // An earlier attempt committed 4 of 10 at cursor 4, and its retry keeps both.
    /// let run = HandlerInvocation::new(Duration::from_secs(5))?
    ///     .with_progress(Some(4), Some(10))?
    ///     .with_checkpoint(json!(4))
    ///     .execute(&CountOn.into_job_handler(), json!({}))
    ///     .await;
    /// // 12 of 10 is refused, as the worker refuses it against the locked row.
    /// let HandlerExit::Returned(Err(failure)) = run.exit else {
    ///     panic!("bounded: {:?}", run.exit);
    /// };
    /// assert_eq!(failure.code, "example.progress");
    /// assert_eq!(
    ///     (run.persisted.progress_done, run.persisted.progress_total),
    ///     (Some(4), Some(10))
    /// );
    ///
    /// // A pair the row would reject is refused before any handler runs.
    /// assert_eq!(
    ///     HandlerInvocation::new(Duration::from_secs(5))?
    ///         .with_progress(Some(11), Some(10))
    ///         .map(|_| ()),
    ///     Err(JobProgressValidationError::DoneExceedsTotal { done: 11, total: 10 })
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// # })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn with_progress(
        mut self,
        progress_done: Option<i64>,
        progress_total: Option<i64>,
    ) -> Result<Self, JobProgressValidationError> {
        validate_job_progress(progress_done, progress_total)?;
        self.progress_done = progress_done;
        self.progress_total = progress_total;
        Ok(self)
    }

    /// Return the `JobContext` passed to the handler (custom from [`Self::for_context`] or
    /// synthetic run 1 / attempt 1 from [`Self::new`]).
    #[must_use]
    pub fn context(&self) -> &JobContext {
        &self.context
    }

    /// Drive `handler` to completion or deadline, matching worker dispatch and timeout rules.
    /// Exits at or after the deadline report [`HandlerExit::TimedOut`]; pre-deadline panics
    /// report [`HandlerExit::Panicked`], while drop panics propagate to the caller.
    pub async fn execute<H: JobHandler + ?Sized>(self, handler: &H, payload: Value) -> HandlerRun {
        let Self {
            budget,
            context,
            progress_done,
            progress_total,
        } = self;
        let owner = JobInvocationOwner::new();
        let services = Services {
            deadline: Instant::now() + budget,
            invocation: owner.invocation(),
            persisted: Mutex::new(PersistedProgress {
                progress_done,
                progress_total,
                checkpoint: context.checkpoint.clone(),
            }),
            contained_interruptions: Mutex::default(),
        };
        let exit = {
            let execution = JobExecution::new(&context, &services);
            let dispatch =
                pin!(async move { handler.execute_with_services(execution, payload).await });
            match tokio::time::timeout_at(services.deadline, CatchUnwind(dispatch)).await {
                Ok(observed) if Instant::now() < services.deadline => match observed {
                    Ok(returned) => HandlerExit::Returned(returned),
                    Err(payload) => {
                        let message = panic_message(&*payload);
                        release_panic_payload(payload);
                        HandlerExit::Panicked(message)
                    }
                },
                Ok(Err(payload)) => {
                    release_panic_payload(payload);
                    HandlerExit::TimedOut
                }
                _ => HandlerExit::TimedOut,
            }
        };
        let exit_hook_panics = owner.end();
        let (persisted, contained_interruptions) = services.into_evidence();
        HandlerRun {
            exit,
            persisted,
            exit_hook_panics,
            contained_interruptions,
        }
    }
}

/// Everything one driven invocation left behind.
#[derive(Debug)]
#[must_use = "the exit, persisted progress and contained hook panics are the test's evidence"]
#[non_exhaustive]
pub struct HandlerRun {
    /// How the invocation ended.
    pub exit: HandlerExit,
    /// The durable progress and checkpoint after the last committed write, or
    /// the declared progress and checkpoint when the handler committed none.
    pub persisted: PersistedProgress,
    /// Waiter-wake and exit-hook panics contained at invocation end; assert empty in tests.
    pub exit_hook_panics: JobInvocationHookPanics,
    /// Contained callback interruptions reported by the handler in report order.
    /// Includes [`crate::PhasedJob`] phase drop panics and disqualifies conservative cleanup.
    pub contained_interruptions: Vec<JobCallbackInterruption>,
}

/// How a driven handler invocation ended, as the worker would observe it.
///
/// Lease loss is not representable here: there is no lease.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an exit that is not inspected proves nothing about the handler"]
pub enum HandlerExit {
    /// Handler result observed strictly before the deadline (no durable policy applied).
    Returned(Result<JobCompletion, JobFailure>),
    /// No result was observed strictly before the deadline. The handler
    /// future was destroyed; the worker records `job.timeout_exceeded`.
    TimedOut,
    /// Pre-deadline panic message; non-string payloads leak rather than dropping.
    Panicked(String),
}

/// Retained job progress after the invocation, merged across [`JobExecution::persist_progress`]
/// writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedProgress {
    /// Completed work: the latest committed value, starting from the declared
    /// one.
    pub progress_done: Option<i64>,
    /// Total work: the latest committed value, starting from the declared one.
    pub progress_total: Option<i64>,
    /// The latest committed checkpoint, starting from the declared one.
    pub checkpoint: Option<Value>,
}

struct Services {
    deadline: Instant,
    invocation: JobInvocation,
    persisted: Mutex<PersistedProgress>,
    contained_interruptions: Mutex<Vec<JobCallbackInterruption>>,
}

impl Services {
    fn into_evidence(self) -> (PersistedProgress, Vec<JobCallbackInterruption>) {
        (
            self.persisted
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
            self.contained_interruptions
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

#[async_trait]
impl JobExecutionServices for Services {
    fn deadline(&self) -> std::time::Instant {
        self.deadline.into_std()
    }

    fn remaining_budget(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn invocation(&self) -> Option<JobInvocation> {
        Some(self.invocation.clone())
    }

    // Retained as the worker retains it: one record per report.
    fn record_contained_interruption(&self, interruption: JobCallbackInterruption) {
        self.contained_interruptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(interruption);
    }

    async fn persist_progress(
        &self,
        update: JobExecutionUpdate<'_>,
    ) -> Result<(), JobExecutionError> {
        if Instant::now() >= self.deadline {
            return Err(JobExecutionError::DeadlineElapsed);
        }
        let mut persisted = self
            .persisted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let progress_done = update.progress_done.or(persisted.progress_done);
        let progress_total = update.progress_total.or(persisted.progress_total);
        validate_job_progress(progress_done, progress_total)
            .map_err(JobExecutionError::InvalidProgress)?;
        persisted.progress_done = progress_done;
        persisted.progress_total = progress_total;
        if let Some(checkpoint) = update.checkpoint {
            persisted.checkpoint = Some(checkpoint.clone());
        }
        Ok(())
    }
}

struct CatchUnwind<F>(F);

impl<F: Future + Unpin> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match catch_unwind(AssertUnwindSafe(|| Pin::new(&mut self.0).poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        return (*message).to_owned();
    }
    "non-string panic payload".to_owned()
}

fn release_panic_payload(payload: Box<dyn Any + Send>) {
    if !payload.is::<String>() && !payload.is::<&'static str>() {
        std::mem::forget(payload);
    }
}

#[cfg(test)]
mod invocation_tests;
