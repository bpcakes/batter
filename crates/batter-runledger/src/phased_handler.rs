mod late;
use crate::{JobPhasesRejection, job_phases};
use batter_core::{
    ConfigurationError,
    command::CommandCause,
    operation::{
        Interruption, OperationContext, OperationPhases, PhaseOutcome, PhasedFailure,
        low_level::{ScopedPhaseResult, ScopedPhases, drive_phases},
    },
};
pub use late::{LateJobFinalization, LateJobSettlement};
use late::{RecoveredCompletion, late_value};
use runledger_core::{
    jobs::{
        JobCallbackInterruption, JobCompletion, JobContext, JobDeadLetterInfo, JobExecution,
        JobFailure, JobHandler, JobType,
    },
    prelude::async_trait,
};
use serde_json::Value;
use std::{fmt, time::Duration};

/// Work-phase access to borrowed native services and the shortened budget.
/// Neither finalization nor its context is available here.
pub struct JobWork<'a> {
    execution: JobExecution<'a>,
    context: &'a OperationContext,
}
impl JobWork<'_> {
    /// Native progress/checkpoint services, retaining their lease fencing.
    pub fn execution(&self) -> JobExecution<'_> {
        self.execution
    }
    /// Work deadline and cancellation lineage derived from this invocation.
    pub fn context(&self) -> &OperationContext {
        self.context
    }
}

/// Finalization access, created only after work-future destruction.
pub struct JobFinalization<'a, T, E> {
    execution: JobExecution<'a>,
    context: &'a OperationContext,
    work: &'a PhaseOutcome<T, E>,
}
impl<T, E> JobFinalization<'_, T, E> {
    /// The same native services used by work; no new lease or deadline.
    pub fn execution(&self) -> JobExecution<'_> {
        self.execution
    }
    /// The original native deadline, including the reserved time.
    pub fn context(&self) -> &OperationContext {
        self.context
    }
    /// Complete work evidence, including panic and interrupted-return evidence.
    pub fn work(&self) -> &PhaseOutcome<T, E> {
        self.work
    }
}

/// Complete evidence presented to application failure classification.
/// A failure classifier must return a native failure, never a successful job.
#[must_use = "classify the complete invocation failure"]
pub enum PhasedJobFailure<T, E> {
    /// No phase ran because the invocation could not supply valid phases.
    Rejected(JobPhasesRejection),
    /// At least one phase failed; both outcomes remain available.
    Phases(PhasedFailure<T, E, JobCompletion, E>),
}
impl<T, E> PhasedJobFailure<T, E> {
    /// True if no phase ran because invocation phase setup was rejected.
    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected(_))
    }

    /// Retained work phase outcome, if phases ran and the coordinator finished normally.
    pub fn work(&self) -> Option<&PhaseOutcome<T, E>> {
        match self {
            Self::Phases(phases) => Some(phases.report()?.work()),
            Self::Rejected(_) => None,
        }
    }

    /// Retained finalization phase outcome, if phases ran and the coordinator finished normally.
    pub fn finalization(&self) -> Option<&PhaseOutcome<JobCompletion, E>> {
        match self {
            Self::Phases(phases) => Some(phases.report()?.finalization()),
            Self::Rejected(_) => None,
        }
    }

    /// Borrow the application error returned by `work`, if it returned `Err(error)`.
    pub fn work_error(&self) -> Option<&E> {
        self.work()?.returned_error()
    }

    /// Borrow the application error returned by `finalize` or `settle_late`, if any.
    pub fn finalization_error(&self) -> Option<&E> {
        self.finalization()?.returned_error()
    }

    /// True if `work` was interrupted by its shortened deadline.
    pub fn is_work_timed_out(&self) -> bool {
        self.work().is_some_and(PhaseOutcome::is_timed_out)
    }

    /// True if `work` was interrupted by deadline or cancellation.
    pub fn is_work_interrupted(&self) -> bool {
        self.work().is_some_and(|w| w.interruption().is_some())
    }

    /// True if `work` panicked while running or during destruction.
    pub fn is_work_panicked(&self) -> bool {
        self.work().is_some_and(PhaseOutcome::is_panicked)
    }
}
impl<T, E> fmt::Debug for PhasedJobFailure<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(error) => f.debug_tuple("Rejected").field(error).finish(),
            Self::Phases(error) => f.debug_tuple("Phases").field(error).finish(),
        }
    }
}

/// Work and finalization callbacks registered through [`PhasedJob`].
/// Finalization runs even if work errors or panics while live; use [`Self::settle_late`]
/// to recover a late value, and classify application failures in `failed`.
#[async_trait]
pub trait PhasedJobHandler: Send + Sync {
    /// Provisional work output, available to finalization by reference.
    type Output: Send + Sync;
    /// Concrete application failure, retained separately for both phases.
    type Error: Send + Sync;
    /// Stable native job identity.
    fn job_type(&self) -> JobType<'static>;
    /// Perform work under its shortened deadline.
    async fn work(&self, scope: JobWork<'_>, payload: Value) -> Result<Self::Output, Self::Error>;
    /// Record the outcome using the reserve and return the proposed completion.
    async fn finalize(
        &self,
        scope: JobFinalization<'_, Self::Output, Self::Error>,
    ) -> Result<JobCompletion, Self::Error>;
    /// Optionally settle a late successful work value; defaults to calling [`Self::finalize`].
    /// Accepted proposals replace finalization after a final authority check; errors or panics
    /// still reach [`Self::failed`].
    ///
    /// ```
    /// # use batter_runledger::{LateJobFinalization, LateJobSettlement};
    /// # use runledger_core::jobs::{JobCompletion, JobExecutionError};
    /// // A settlement helper for a handler whose Output is u64:
    /// fn settle_late<'a>(scope: LateJobFinalization<'a, u64>)
    ///     -> LateJobSettlement<'a, JobExecutionError> {
    ///     scope.settle(async move |scope| {
    ///         scope.execution().save_checkpoint(scope.value()).await?;
    ///         Ok(JobCompletion::success())
    ///     })
    /// }
    /// ```
    fn settle_late<'a>(
        &'a self,
        scope: LateJobFinalization<'a, Self::Output>,
    ) -> LateJobSettlement<'a, Self::Error> {
        scope.decline()
    }
    /// Classify all retained failure evidence into native job policy.
    fn failed(&self, failure: PhasedJobFailure<Self::Output, Self::Error>) -> JobFailure;
    /// Native dead-letter callback, outside the work/finalization phases. Called at most once, best
    /// effort: a crash, a stop, a panic or the 10-second limit can lose it, and cancellation never
    /// calls it. See [`JobHandler::on_dead_letter`].
    async fn on_dead_letter(
        &self,
        _context: JobContext,
        _payload: Value,
        _info: JobDeadLetterInfo,
    ) {
    }
}

/// Native handler adapter owning ordered work/finalization phases and phase deadlines.
/// Interrupted phases report via [`JobExecution::record_contained_interruption`]; work needing
/// a recoverable timeout must use an earlier child deadline than the phase backstop.
///
/// ```compile_fail,E0432
/// use batter_runledger::job_phases;
/// ```
///
/// ```
/// use batter_runledger::{PhasedJob, PhasedJobHandler, PhasedJobFailure, JobWork, JobFinalization};
/// use runledger_core::{jobs::{JobType, JobCompletion, JobFailure, JobExecutionError}, prelude::async_trait};
/// use serde_json::Value;
/// use std::time::Duration;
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
///         JobFailure::terminal("example.count_failed", "Count phases failed.")
///     }
/// }
/// let handler = PhasedJob::new(Count, Duration::from_millis(200))?;
/// # let _ = handler;
/// # Ok::<(), batter_core::ConfigurationError>(())
/// ```
///
/// ```compile_fail,E0599
/// fn early(work: batter_runledger::JobWork<'_>) { work.finalization(); }
/// ```
///
/// ```compile_fail,E0451
/// fn forge(execution: runledger_core::jobs::JobExecution<'_>,
///     context: &batter_core::operation::OperationContext) {
///     let _ = batter_runledger::JobWork { execution, context };
/// }
/// ```
pub struct PhasedJob<H> {
    handler: H,
    reserve: Duration,
}
impl<H: PhasedJobHandler> PhasedJob<H> {
    /// Wrap `handler` with a positive finalization reserve (at most one year).
    /// Rejects zero or out-of-range reserves before registration.
    pub fn new(handler: H, reserve: Duration) -> Result<Self, ConfigurationError> {
        OperationPhases::validate_reserve(reserve)?;
        Ok(Self { handler, reserve })
    }
}

#[async_trait]
impl<H: PhasedJobHandler> JobHandler for PhasedJob<H> {
    fn job_type(&self) -> JobType<'static> {
        self.handler.job_type()
    }
    async fn execute(&self, _: JobContext, _: Value) -> Result<JobCompletion, JobFailure> {
        Err(JobFailure::terminal(
            "job.execution_services_required",
            "This handler requires runtime-owned execution services.",
        ))
    }
    async fn execute_with_services(
        &self,
        execution: JobExecution<'_>,
        payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        batter_core::telemetry::with_current_dispatch(async {
            let phases = job_phases(execution, self.reserve)
                .map_err(|error| self.handler.failed(PhasedJobFailure::Rejected(error)))?;
            let mut driver = Driver {
                handler: &self.handler,
                execution,
                state: DriverState::Ready(payload),
            };
            let result = drive_phases(phases, &mut driver).await;
            driver.report_last_phase(&result);
            match result {
                Ok((_work, completion)) => Ok(completion),
                Err(error) => {
                    if matches!(driver.state, DriverState::SettlingLate)
                        && let Some(recovered) = RecoveredCompletion::checked(&error, execution)
                    {
                        return Ok(recovered.into_completion());
                    }
                    Err(self.handler.failed(PhasedJobFailure::Phases(error)))
                }
            }
        })
        .await
    }
    async fn on_dead_letter(&self, context: JobContext, payload: Value, info: JobDeadLetterInfo) {
        self.handler.on_dead_letter(context, payload, info).await;
    }
}

struct Driver<'a, H> {
    handler: &'a H,
    execution: JobExecution<'a>,
    state: DriverState,
}

enum DriverState {
    // Work's callback was never created.
    Ready(Value),
    // Work's callback was created; its outcome is unreported.
    Working,
    // Work is accounted for; the ordinary finalizer was entered.
    Finalizing,
    // Work is accounted for; late settlement was proposed.
    SettlingLate,
}

impl<H: PhasedJobHandler> Driver<'_, H> {
    // The kernel has destroyed every callback it created. Only the phase this
    // driver last entered can still be unreported.
    fn report_last_phase(&self, result: &ScopedPhaseResult<Self>) {
        // Both phases succeeded, so neither callback was interrupted.
        let Err(failure) = result else {
            return;
        };
        let report = match failure {
            PhasedFailure::Report(report) => report,
            // Unreachable with the borrowing kernel; an unknown fate counts.
            PhasedFailure::Coordinator(_) => {
                if !matches!(self.state, DriverState::Ready(_)) {
                    self.execution
                        .record_contained_interruption(JobCallbackInterruption::Panicked);
                }
                return;
            }
        };
        match self.state {
            DriverState::Ready(_) => {}
            DriverState::Working => report_phase(self.execution, report.work()),
            DriverState::Finalizing | DriverState::SettlingLate => {
                report_phase(self.execution, report.finalization());
            }
        }
    }
}

// Report a created callback the kernel interrupted rather than saw return. The
// primary cause wins over a following destruction panic: at most one report.
fn report_phase<T, E>(execution: JobExecution<'_>, phase: &PhaseOutcome<T, E>) {
    if let Some(interruption) = contained_interruption(phase) {
        execution.record_contained_interruption(interruption);
    }
}

fn contained_interruption<T, E>(phase: &PhaseOutcome<T, E>) -> Option<JobCallbackInterruption> {
    let failure = phase.classify().err()?;
    match failure.returned_result() {
        Err(CommandCause::Panicked(_)) => Some(JobCallbackInterruption::Panicked),
        // A created callback is interrupted only by destroying it while pending.
        Err(CommandCause::Interrupted(Interruption::DeadlineExceeded)) => {
            Some(JobCallbackInterruption::TimedOut)
        }
        Err(CommandCause::Interrupted(Interruption::Cancelled)) => {
            Some(JobCallbackInterruption::Cancelled)
        }
        // A returned callback, even late, is interrupted only by a Drop panic.
        Ok(_) | Err(CommandCause::Failed(_)) => failure
            .destruction_panic()
            .map(|_| JobCallbackInterruption::Panicked),
    }
}

impl<'a, H: PhasedJobHandler> ScopedPhases for Driver<'a, H> {
    type Work = H::Output;
    type WorkError = H::Error;
    type Final = JobCompletion;
    type FinalError = H::Error;
    // Keep callback futures intact for the kernel's separate return/Drop checks.
    fn work<'s>(
        &'s mut self,
        context: &'s OperationContext,
    ) -> impl std::future::Future<Output = Result<H::Output, H::Error>> + Send + 's {
        let DriverState::Ready(payload) = std::mem::replace(&mut self.state, DriverState::Working)
        else {
            unreachable!("phase kernel invokes work once");
        };
        self.handler.work(
            JobWork {
                execution: self.execution,
                context,
            },
            payload,
        )
    }
    fn finalize<'s>(
        &'s mut self,
        context: &'s OperationContext,
        work: &'s PhaseOutcome<H::Output, H::Error>,
    ) -> impl std::future::Future<Output = Result<JobCompletion, H::Error>> + Send + 's {
        // Work's future is destroyed: report it before finalization code can
        // run or panic, leaving Working first so such a panic is finalization's.
        if let DriverState::Working = std::mem::replace(&mut self.state, DriverState::Finalizing) {
            report_phase(self.execution, work);
        }
        if let Some(value) = late_value(work)
            && let Some(future) = self
                .handler
                .settle_late(LateJobFinalization {
                    execution: self.execution,
                    context,
                    value,
                })
                .0
        {
            self.state = DriverState::SettlingLate;
            return future;
        }
        self.handler.finalize(JobFinalization {
            execution: self.execution,
            context,
            work,
        })
    }
}
