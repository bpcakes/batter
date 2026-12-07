//! Protected work/finalization sequencing inside a native handler invocation.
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
impl<T, E> fmt::Debug for PhasedJobFailure<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(error) => f.debug_tuple("Rejected").field(error).finish(),
            Self::Phases(error) => f.debug_tuple("Phases").field(error).finish(),
        }
    }
}

/// Application phases registered through [`PhasedJob`]. Both callbacks may
/// borrow `self` and native execution services across awaits.
///
/// The adapter owns ordering, phase deadlines, child cancellation, destruction
/// and failure retention. An early `?` or panic in work still reaches finalization
/// while the invocation remains live. The final completion is accepted only
/// when both phases succeed, unless [`Self::settle_late`] explicitly settles a
/// qualifying late value. Application error/retry policy stays in `failed`.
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
    /// Optionally settle a retained successful value after work's shortened
    /// deadline. Default: decline recovery and call [`Self::finalize`].
    ///
    /// Called only without work cancellation or panic. An accepted proposal
    /// replaces ordinary finalization; errors, interruption and destruction
    /// panics still reach [`Self::failed`] with both phase outcomes. The adapter
    /// accepts recovery only after successful finalization and a final native
    /// authority check. Settlement cannot make application writes and native
    /// completion persistence atomic.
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
    /// Native dead-letter callback, outside the work/finalization phases.
    async fn on_dead_letter(
        &self,
        _context: JobContext,
        _payload: Value,
        _info: JobDeadLetterInfo,
    ) {
    }
}

/// A native handler whose work/finalization sequence is owned by the adapter.
/// Register this value directly with the native registry or catalog.
///
/// Migration: `job_phases` was removed. Move work and finalization into
/// `PhasedJobHandler` and register this adapter. No deprecated shim is kept
/// because exposing the phase pair restores skipped or reordered finalization.
///
/// ```compile_fail,E0432
/// use batter_runledger::job_phases;
/// ```
///
/// No separately cancellable phase runner is exposed on the consumer path.
/// The native worker owns the entire invocation. Lease loss, the native deadline
/// or task destruction ends that authority and may interrupt finalization; this
/// does not promise asynchronous Drop, detached-task joins or remote rollback.
/// It cannot run finalization after native invocation death. Custom runtimes
/// must obey `JobHandler::execute_with_services`'s ownership contract.
///
/// A phase the adapter interrupts is reported to the native runtime through
/// [`JobExecution::record_contained_interruption`] as soon as its future is
/// destroyed, before `failed` runs: a panic while creating, polling or
/// destroying a phase future, or a phase future destroyed while pending at its
/// deadline or after cancellation. Each interrupted phase produces one report.
/// If destruction also panics, the first interruption determines the report
/// and the phase outcome retains the destruction panic. The worker records
/// the report as a handler panic or timeout, which disqualifies dependency
/// cleanup under conservative registration. A phase that returned, even late or with an error,
/// reports nothing if its future was destroyed without panic. A phase that
/// never started also reports nothing. Reporting does not alter the
/// handler's return value, so `failed` still classifies the durable outcome
/// when the handler returns before the native deadline and while its lease
/// remains valid; otherwise the worker may interrupt finalization before
/// `failed` runs or supersede its returned failure with `job.timeout_exceeded`
/// or a lease-loss abort. The phase deadline is therefore a backstop: work that turns
/// an expired wait into its own result needs an earlier budget, such as
/// `scope.context().child_until(earlier)`. A wait that shares the phase deadline
/// can lose to the adapter, which checks the deadline before polling work.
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
/// Work cannot access finalization or forge its scope:
/// ```compile_fail,E0599
/// fn early(work: batter_runledger::JobWork<'_>) { work.finalization(); }
/// ```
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
    /// Validate a positive, clock-representable reserve of at most one year
    /// before registration. Per-invocation checks reject deadlines that leave
    /// no work time before any callback runs.
    /// Migration: `job_phases(execution, Duration::ZERO)` had no reserve; this
    /// protected handler requires a positive reserve for finalization.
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
// The kernel owns entry into work and one finalizer (work preflight may refuse).
// Keeping these states together excludes payload/settlement flag combinations.
// Each state also names the one phase whose interruption is still unreported.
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
