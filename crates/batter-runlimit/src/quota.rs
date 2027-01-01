//! Admission owns entry into a work factory, preserving native results.

pub(crate) mod observation;

use observation::CheckObservation;

use batter_core::operation::{Interruption, OperationContext, OperationError};
use runlimit_core::{
    Allowance, BatchDecision, BatchDecisionView, Check, ConsumptionStatus, Delay, Denial, Limiter,
    QuotaDenial, RateLimitPolicy,
};
use std::{
    fmt,
    future::{Future, poll_fn},
    num::NonZeroUsize,
    pin::{Pin, pin},
    sync::Arc,
};

type NativeCheck<'a, E> = Pin<Box<dyn Future<Output = Result<BatchDecision, E>> + Send + 'a>>;
type AdmittedWork<'a, T, E> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

/// A narrow bridge; native policy, storage, and error types stay upstream.
pub trait ConsumptionError: std::error::Error + Send + Sync + 'static {
    /// Native evidence about consumption; unknown variants must stay uncertain.
    fn consumption(&self) -> ConsumptionStatus;
}

#[cfg(feature = "memory")]
impl ConsumptionError for runlimit_memory::MemoryBatchError {
    fn consumption(&self) -> ConsumptionStatus {
        use runlimit_memory::MemoryBatchError::*;
        match self {
            InvalidBatch(_) | BatchExceedsShardCapacity { .. } | PoisonedShard { .. } => {
                ConsumptionStatus::NotConsumed
            }
        }
    }
}

#[cfg(feature = "postgres")]
impl ConsumptionError for runlimit_postgres::BatchCheckError {
    fn consumption(&self) -> ConsumptionStatus {
        self.consumption()
    }
}

#[cfg(feature = "memory")]
impl ConsumptionError for runlimit_memory::GcraBatchError {
    fn consumption(&self) -> ConsumptionStatus {
        match self {
            Self::Store(error) => error.consumption(),
            Self::ArithmeticOverflow => ConsumptionStatus::NotConsumed,
        }
    }
}

/// The protected path cannot accidentally admit an empty set of quotas.
pub struct Checks<'a, P: RateLimitPolicy> {
    checks: &'a [Check<'a, P>],
    acknowledged_success: bool,
}

/// A protected quota boundary requires at least one native check.
#[derive(Debug, thiserror::Error)]
#[error("at least one quota check is required")]
pub struct EmptyChecks;

impl<'a, P: RateLimitPolicy> Checks<'a, P> {
    /// Require at least one native check. Upstream validates all batch semantics.
    /// See the crate example for policy, subject and batch construction.
    pub fn new(checks: &'a [Check<'a, P>]) -> Result<Self, EmptyChecks> {
        if checks.is_empty() {
            return Err(EmptyChecks);
        }
        Ok(Self {
            checks,
            acknowledged_success: false,
        })
    }

    /// Use only when every work success proves a durable acknowledgement.
    /// A ready success then survives interruption in the final poll of [`Quota::run`].
    /// Pending work and failures retain the normal deadline and cancellation checks.
    pub fn with_acknowledged_success(mut self) -> Self {
        self.acknowledged_success = true;
        self
    }
}

/// Progress observed when quota admission was interrupted; consumption remains unknown.
///
/// ```
/// use batter_runlimit::{InterruptedCheck, RunResult};
/// fn interrupted_check<T, E, B>(result: &RunResult<T, E, B>) -> Option<InterruptedCheck> {
///     match result {
///         RunResult::Interrupted { check, .. } => Some(*check),
///         _ => None,
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptedCheck {
    /// No native check was invoked.
    NotStarted,
    /// The native check was invoked without an observed result.
    InFlight,
}

/// Native batch of consumed `Allowance` values in caller-supplied check order.
#[derive(Debug)]
pub struct AllowedBatch(Vec<Allowance>);

impl AllowedBatch {
    /// Number of allowances retained from the native batch.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the native batch contained no allowances.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Inspect each native allowance in caller-supplied order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Allowance> + '_ {
        self.0.iter().copied()
    }
}

/// A native batch result that permitted application work.
#[derive(Debug)]
pub enum Admission {
    /// All checks were allowed and consumed in caller-supplied order.
    Allowed {
        /// One native allowance per supplied check.
        allowances: AllowedBatch,
    },
    /// A native quota denial allowed work under an explicit shadow policy.
    ShadowDenied {
        /// Index of the denied check in the original batch.
        index: usize,
        /// Validated number of checks in the evaluated batch.
        batch_size: NonZeroUsize,
        /// Native validated quota-denial details.
        denial: QuotaDenial,
    },
}

/// A quota grant is kept separate from the outcome of the admitted application work.
/// Storage-capacity exhaustion is a separate variant from quota rejection so callers cannot
/// silently treat backend capacity limits as tenant rate limits.
///
/// ```compile_fail,E0004
/// use batter_runlimit::RunResult;
///
/// fn must_handle_storage_capacity<T, E, B>(result: RunResult<T, E, B>) {
///     match result {
///         RunResult::Admitted { .. }
///         | RunResult::Rejected { .. }
///         | RunResult::Backend { .. }
///         | RunResult::Interrupted { .. } => {}
///     }
/// }
/// ```
///
/// ```
/// use batter_runlimit::RunResult;
///
/// fn handles_storage_capacity<T, E, B>(result: RunResult<T, E, B>) {
///     match result {
///         RunResult::Admitted { .. }
///         | RunResult::Rejected { .. }
///         | RunResult::StorageCapacity { .. }
///         | RunResult::Backend { .. }
///         | RunResult::Interrupted { .. } => {}
///     }
/// }
/// ```
#[must_use]
pub enum RunResult<T, E, B> {
    /// An enforced quota denial prevented factory invocation.
    Rejected {
        /// Index of the denied check in the original batch.
        index: usize,
        /// Validated number of checks in the evaluated batch.
        batch_size: NonZeroUsize,
        /// Native quota denial details, including any retry lower bound.
        denial: QuotaDenial,
    },
    /// Bounded storage could not allocate state; prevents factory invocation even under `QuotaMode::Shadow`.
    StorageCapacity {
        /// Index of the check that hit storage capacity in the original batch.
        index: usize,
        /// Validated number of checks in the evaluated batch.
        batch_size: NonZeroUsize,
        /// Delay until the backend's earliest known expiry, when known.
        retry_after: Option<Delay>,
    },
    /// Native failure prevented work; no automatic retry follows.
    Backend {
        /// Concrete native failure, never automatically formatted or logged.
        error: B,
        /// Independently retained consumption evidence.
        consumption: ConsumptionStatus,
    },
    /// Admission was interrupted; in-flight does not mean local work still runs.
    Interrupted {
        /// Cancellation or total-deadline exhaustion.
        reason: Interruption,
        /// Whether the native check had started before interruption.
        check: InterruptedCheck,
    },
    /// Quota permitted work; cancellation may still prevent factory invocation.
    Admitted {
        /// Narrowed native result that permitted work.
        admission: Admission,
        /// Work result under the same parent budget, preserving concrete errors.
        work: Result<T, OperationError<E>>,
    },
}

impl<T, E, B> fmt::Debug for RunResult<T, E, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected {
                index,
                batch_size,
                denial,
            } => f
                .debug_struct("RunResult::Rejected")
                .field("index", index)
                .field("batch_size", batch_size)
                .field("denial", denial)
                .finish(),
            Self::StorageCapacity {
                index,
                batch_size,
                retry_after,
            } => f
                .debug_struct("RunResult::StorageCapacity")
                .field("index", index)
                .field("batch_size", batch_size)
                .field("retry_after", retry_after)
                .finish(),
            Self::Backend { consumption, .. } => f
                .debug_struct("RunResult::Backend")
                .field("consumption", consumption)
                .finish_non_exhaustive(),
            Self::Interrupted { reason, check } => f
                .debug_struct("RunResult::Interrupted")
                .field("reason", reason)
                .field("check", check)
                .finish(),
            Self::Admitted { admission, work } => {
                let outcome = match work {
                    Ok(_) => "Ok(..)",
                    Err(OperationError::Failed(_)) => "Err(Failed(..))",
                    Err(OperationError::Interrupted(Interruption::Cancelled)) => {
                        "Err(Interrupted(Cancelled))"
                    }
                    Err(OperationError::Interrupted(Interruption::DeadlineExceeded)) => {
                        "Err(Interrupted(DeadlineExceeded))"
                    }
                };
                f.debug_struct("RunResult::Admitted")
                    .field("admission", admission)
                    .field("work", &outcome)
                    .finish()
            }
        }
    }
}

/// Shared native limiter whose execution path owns admission before work.
/// Construction is inert. Native resource initialization remains upstream-owned.
pub struct Quota<L> {
    limiter: Arc<L>,
}

impl<L> Clone for Quota<L> {
    fn clone(&self) -> Self {
        Self {
            limiter: self.limiter.clone(),
        }
    }
}

impl<L: Limiter> Quota<L>
where
    L::CheckAllError: ConsumptionError,
{
    /// Share a prepared native limiter. See the crate-level runnable example.
    pub fn new(limiter: L) -> Self {
        Self {
            limiter: Arc::new(limiter),
        }
    }

    /// Perform one atomic quota admission and run the returned `Send` work future under the
    /// parent budget. Lazy until polled; never retries, refunds quota, or spawns detached work.
    ///
    /// ```compile_fail
    /// # use batter_core::operation::OperationContext;
    /// # use batter_runlimit::{Checks, ConsumptionError, Quota, native::Limiter};
    /// # async fn example<L: Limiter>(quota: &Quota<L>, context: &OperationContext,
    /// #     checks: Checks<'_, L::Policy>) where L::CheckAllError: ConsumptionError {
    /// let shared = std::rc::Rc::new(String::from("record"));
    /// let _ = quota.run(context, checks, move |_| async move {
    ///     tokio::task::yield_now().await;
    ///     Ok::<_, std::convert::Infallible>(shared.len())
    /// }).await;
    /// # }
    /// ```
    ///
    /// ```no_run
    /// # use batter_core::operation::OperationContext;
    /// # use batter_runlimit::{Checks, ConsumptionError, Quota, native::Limiter};
    /// # async fn example<L: Limiter>(quota: &Quota<L>, context: &OperationContext,
    /// #     checks: Checks<'_, L::Policy>) where L::CheckAllError: ConsumptionError {
    /// let shared = std::sync::Arc::new(String::from("record"));
    /// let _ = quota.run(context, checks, move |_| async move {
    ///     tokio::task::yield_now().await;
    ///     Ok::<_, std::convert::Infallible>(shared.len())
    /// }).await;
    /// # }
    /// ```
    pub async fn run<T, E, F, Fut>(
        &self,
        context: &OperationContext,
        checks: Checks<'_, L::Policy>,
        work: F,
    ) -> RunResult<T, E, L::CheckAllError>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>> + Send,
    {
        batter_core::telemetry::with_current_dispatch(self.run_recorded(
            context,
            checks,
            CheckObservation::Unrecorded,
            |scope| -> AdmittedWork<'_, T, E> { Box::pin(work(scope)) },
        ))
        .await
    }

    pub(crate) async fn run_recorded<T, E, F, Fut>(
        &self,
        context: &OperationContext,
        checks: Checks<'_, L::Policy>,
        observation: CheckObservation,
        work: F,
    ) -> RunResult<T, E, L::CheckAllError>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let recheck_work = matches!(observation, CheckObservation::Unrecorded);
        let mut interrupted_check = InterruptedCheck::NotStarted;
        let result = context
            .run("quota.check", |_| async {
                interrupted_check = InterruptedCheck::InFlight;
                let observation = observation.start();
                let check: NativeCheck<'_, L::CheckAllError> =
                    Box::pin(self.limiter.check_all(checks.checks));
                let result = check.await;
                observation.finish(result.as_ref().map_err(ConsumptionError::consumption));
                result
            })
            .await;
        match result {
            Ok(decision) => {
                let admission = match decision.view() {
                    BatchDecisionView::Denied {
                        index,
                        batch_size,
                        denial: Denial::QuotaExceeded(denial),
                    } => {
                        return RunResult::Rejected {
                            index,
                            batch_size,
                            denial,
                        };
                    }
                    BatchDecisionView::Denied {
                        index,
                        batch_size,
                        denial: Denial::StorageCapacity { retry_after },
                    } => {
                        return RunResult::StorageCapacity {
                            index,
                            batch_size,
                            retry_after,
                        };
                    }
                    BatchDecisionView::Allowed { allowances } => Admission::Allowed {
                        allowances: AllowedBatch(allowances.to_vec()),
                    },
                    BatchDecisionView::ShadowDenied {
                        index,
                        batch_size,
                        denial,
                    } => Admission::ShadowDenied {
                        index,
                        batch_size,
                        denial,
                    },
                };
                let acknowledged = checks.acknowledged_success;
                let execute = |scope| async move {
                    // A self-wake can beat the deadline timer. Check before polling, including
                    // before calling the factory, so a ready receipt survives its entire poll.
                    let mut future = pin!(async move { work(scope).await });
                    poll_fn(|cx| {
                        if acknowledged {
                            context.check()?;
                        }
                        future.as_mut().poll(cx).map(Ok)
                    })
                    .await
                };
                let work = context
                    .run_resolved("quota.work", execute, |result| {
                        let outcome = match result {
                            Ok(outcome) => outcome,
                            Err(
                                OperationError::Failed(reason)
                                | OperationError::Interrupted(reason),
                            ) => {
                                return Err(OperationError::Interrupted(reason));
                            }
                        };
                        // HttpQuota leaves final response selection to batter-axum admission.
                        if recheck_work && !(acknowledged && outcome.is_ok()) {
                            context.check()?;
                        }
                        outcome.map_err(OperationError::Failed)
                    })
                    .await;
                RunResult::Admitted { admission, work }
            }
            Err(OperationError::Failed(error)) => RunResult::Backend {
                consumption: error.consumption(),
                error,
            },
            Err(OperationError::Interrupted(reason)) => RunResult::Interrupted {
                reason,
                check: interrupted_check,
            },
        }
    }
}
