//! Explicit replay policy and budget-aware exponential backoff.
//! Does not auto-retry timeouts, cancellation, or panics, or assume replay safety.
//! Use [`execute`] for deterministic backoff or [`execute_with_jitter`] for jitter.

use crate::{
    ConfigurationError,
    operation::{Interruption, OperationContext, OperationError},
    telemetry::Outcome,
    validation,
};
use std::{convert::Infallible, future::Future, time::Duration};

/// A caller assertion about replay semantics, not a library proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaySafety {
    /// Never start a second attempt.
    Never,
    /// Repetition is intrinsically safe for this operation.
    Idempotent,
    /// A verified external protocol deduplicates repeated effects.
    Deduplicated,
}

/// Application-owned classification of a returned error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    /// Return the error without another attempt.
    Stop,
    /// Use the policy's exponential delay.
    Retry,
    /// Provider delay is a LOWER bound, combined with backoff using max.
    RetryAfter(Duration),
}

/// Validated attempt count and deterministic exponential delay.
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    max_attempts: u32,
    initial: Duration,
    maximum: Duration,
}

impl RetryPolicy {
    /// `max_attempts` includes the initial call. All delays must be positive.
    pub fn new(
        max_attempts: u32,
        initial: Duration,
        maximum: Duration,
    ) -> Result<Self, ConfigurationError> {
        if max_attempts == 0 {
            return Err(ConfigurationError::Zero("max attempts"));
        }
        validation::positive(initial, "initial backoff")?;
        validation::positive(maximum, "maximum backoff")?;
        if maximum < initial {
            return Err(ConfigurationError::InvalidBackoff);
        }
        Ok(Self {
            max_attempts,
            initial,
            maximum,
        })
    }

    /// Total permitted attempts, not additional retries.
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    fn delay(&self, failed_attempt: u32) -> Duration {
        let mut delay = self.initial;
        for _ in 1..failed_attempt {
            delay = delay.saturating_mul(2).min(self.maximum);
            if delay == self.maximum {
                break;
            }
        }
        delay
    }
}

/// Non-clonable per-execution retry options for [`execute_with_options`].
/// Configure an attempt cap or equal jitter ([`RetryOptions::with_jitter`]) per call.
///
/// ```
/// use batter_core::retry::RetryOptions;
///
/// let mut state = 0_u64;
/// let options = RetryOptions::new().with_jitter(move || {
///     state += 1;
///     state
/// });
/// let _ = options;
/// ```
///
/// ```compile_fail
/// use batter_core::retry::RetryOptions;
///
/// let mut state = 0_u64;
/// let options = RetryOptions::new().with_jitter(move || {
///     state += 1;
///     state
/// });
/// let duplicate = options.clone();
/// # let _ = duplicate;
/// ```
#[derive(Debug)]
pub struct RetryOptions<S = fn() -> u64> {
    attempt_maximum: Option<Duration>,
    sample: Option<S>,
}

impl RetryOptions {
    /// Create options that add no policy to the original retry behavior.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<S> RetryOptions<S> {
    /// Cap each attempt (`0 < maximum <= 365 days`) without extending the total context.
    /// Effective deadline is the earlier of this cap and the execution context deadline.
    pub fn with_attempt_maximum(mut self, maximum: Duration) -> Result<Self, ConfigurationError> {
        self.attempt_maximum = Some(validation::positive(maximum, "retry attempt maximum")?);
        Ok(self)
    }

    /// The configured cap for each attempt, if one was selected.
    pub fn attempt_maximum(&self) -> Option<Duration> {
        self.attempt_maximum
    }

    /// Enable equal jitter per [`execute_with_jitter`] using a non-blocking sampler.
    /// Construct and seed `sample` independently for each execution.
    pub fn with_jitter<T>(self, sample: T) -> RetryOptions<T>
    where
        T: FnMut() -> u64,
    {
        RetryOptions {
            attempt_maximum: self.attempt_maximum,
            sample: Some(sample),
        }
    }
}

impl Default for RetryOptions {
    fn default() -> Self {
        Self {
            attempt_maximum: None,
            sample: None,
        }
    }
}

/// Why an application error was returned instead of retried again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The classifier rejected a retry.
    NotRetryable,
    /// Replay was not permitted by the caller.
    ReplayForbidden,
    /// The configured total attempt limit was reached.
    AttemptsExhausted,
    /// The required delay leaves no budget to begin another attempt.
    InsufficientBudget,
}

/// Retry failure preserves the latest application error when one exists.
#[derive(Debug, thiserror::Error)]
pub enum RetryError<E> {
    /// Terminal application failure.
    #[error("retry execution stopped after {attempts} attempt(s): {reason:?}")]
    Stopped {
        /// Number of factories started.
        attempts: u32,
        /// Policy reason, distinct from the application's cause.
        reason: StopReason,
        /// Latest returned application failure.
        #[source]
        error: E,
    },
    /// Interruption is not classified as an automatically replayable error.
    #[error("retry execution interrupted after {attempts} attempt(s): {reason}")]
    Interrupted {
        /// Number of factories started; may be zero.
        attempts: u32,
        /// Cancellation observed in the total or current attempt scope, or the
        /// total deadline.
        reason: Interruption,
        /// Last returned failure, retained even when interrupted in backoff.
        #[source]
        last_error: Option<E>,
    },
}

/// Non-exhaustive failure from `execute_with_options`, supporting per-attempt deadlines
/// unlike [`RetryError`].
///
/// ```
/// use batter_core::retry::RetryExecutionError;
///
/// fn inspect(error: RetryExecutionError<&'static str>) {
///     match error {
///         RetryExecutionError::Stopped { .. }
///         | RetryExecutionError::Interrupted { .. }
///         | RetryExecutionError::AttemptDeadlineExceeded { .. } => {}
///         _ => {}
///     }
/// }
/// ```
///
/// ```compile_fail
/// use batter_core::retry::RetryExecutionError;
///
/// fn inspect(error: RetryExecutionError<&'static str>) {
///     match error {
///         RetryExecutionError::Stopped { .. }
///         | RetryExecutionError::Interrupted { .. }
///         | RetryExecutionError::AttemptDeadlineExceeded { .. } => {}
///     }
/// }
/// ```
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum RetryExecutionError<E> {
    /// Terminal application failure.
    #[error("retry execution stopped after {attempts} attempt(s): {reason:?}")]
    Stopped {
        /// Number of factories started.
        attempts: u32,
        /// Policy reason, distinct from the application's cause.
        reason: StopReason,
        /// Latest returned application failure.
        #[source]
        error: E,
    },
    /// Cancellation observed in the total or current attempt scope, or
    /// expiration of the original total context.
    #[error("retry execution interrupted after {attempts} attempt(s): {reason}")]
    Interrupted {
        /// Number of factories started; may be zero.
        attempts: u32,
        /// Cancellation observed in the total or current attempt scope, or the
        /// total deadline.
        reason: Interruption,
        /// Last returned failure, retained even when interrupted in backoff.
        #[source]
        last_error: Option<E>,
    },
    /// A per-attempt deadline expired while tighter than the total deadline.
    /// Scheduling delays or a long final poll mean the total deadline may also have elapsed.
    #[error("retry attempt deadline exceeded after {attempts} attempt(s)")]
    AttemptDeadlineExceeded {
        /// Number of factories started; may be zero if the cap expires before
        /// a very short first attempt can invoke its factory.
        attempts: u32,
        /// Last failure returned by an earlier attempt, when one exists.
        #[source]
        last_error: Option<E>,
    },
}

impl<E> RetryExecutionError<E> {
    fn into_legacy(self) -> RetryError<E> {
        match self {
            Self::Stopped {
                attempts,
                reason,
                error,
            } => RetryError::Stopped {
                attempts,
                reason,
                error,
            },
            Self::Interrupted {
                attempts,
                reason,
                last_error,
            } => RetryError::Interrupted {
                attempts,
                reason,
                last_error,
            },
            Self::AttemptDeadlineExceeded { .. } => {
                unreachable!("legacy execution does not configure an attempt deadline")
            }
        }
    }
}

/// Per-attempt information, including a child of the execution context.
///
/// An opt-in attempt maximum can further shorten that child's deadline.
#[derive(Clone, Debug)]
pub struct Attempt {
    /// One-based attempt number.
    pub number: u32,
    /// Read-only attempt context bounded by the original deadline and cancelled on attempt end.
    /// Callbacks observe cancellation here; retain owner authority separately to cancel.
    pub context: OperationContext,
}

/// Execute `factory` with explicit replay authorization and one total `context` deadline.
/// Callbacks must not block or detach work; backoff and provider delays count toward budget.
/// Cancellation or deadline expiry before an attempt returns yields [`RetryError::Interrupted`] over `Ok`.
///
/// ```
/// use batter_core::{
///     operation::{Interruption, OperationOwner},
///     retry::{self, ReplaySafety, RetryDecision, RetryError, RetryPolicy},
/// };
/// use std::time::Duration;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let caller = OperationOwner::new(Duration::from_secs(5))?;
/// let retry_owner = caller.context().child(Duration::from_secs(2))?;
/// let sibling = caller.context().child(Duration::from_secs(2))?;
/// let policy = RetryPolicy::new(1, Duration::from_millis(1), Duration::from_millis(1))?;
/// let result = retry::execute(
///     retry_owner.context(),
///     "provider.read",
///     ReplaySafety::Idempotent,
///     &policy,
///     |_| {
///         retry_owner.cancel();
///         async { Ok::<u8, std::io::Error>(7) }
///     },
///     |_| RetryDecision::Stop,
/// ).await;
/// assert!(matches!(result, Err(RetryError::Interrupted {
///     reason: Interruption::Cancelled, ..
/// })));
/// assert!(caller.context().check().is_ok());
/// assert!(sibling.context().check().is_ok());
/// # Ok(())
/// # }
/// ```
pub async fn execute<T, E, F, Fut, C>(
    context: &OperationContext,
    operation: &'static str,
    safety: ReplaySafety,
    policy: &RetryPolicy,
    factory: F,
    classify: C,
) -> Result<T, RetryError<E>>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: FnMut(&E) -> RetryDecision,
{
    execute_with_delay(
        ExecutionSettings::new(context, operation, safety, policy, None),
        |delay| delay,
        factory,
        classify,
    )
    .await
    .map_err(RetryExecutionError::into_legacy)
}

/// Execute with opt-in `RetryOptions` under one total `context` deadline.
/// Tighter per-attempt cap expiry returns [`RetryExecutionError::AttemptDeadlineExceeded`];
/// cancellation or total expiry returns [`RetryExecutionError::Interrupted`].
/// Non-yielding futures are not preempted; check `context` before follow-up work.
pub async fn execute_with_options<T, E, F, Fut, C, S>(
    context: &OperationContext,
    operation: &'static str,
    safety: ReplaySafety,
    policy: &RetryPolicy,
    options: RetryOptions<S>,
    factory: F,
    classify: C,
) -> Result<T, RetryExecutionError<E>>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: FnMut(&E) -> RetryDecision,
    S: FnMut() -> u64,
{
    let RetryOptions {
        attempt_maximum,
        mut sample,
    } = options;
    execute_with_delay(
        ExecutionSettings::new(context, operation, safety, policy, attempt_maximum),
        move |delay| match &mut sample {
            Some(sample) => equal_jitter(delay, sample()),
            None => delay,
        },
        factory,
        classify,
    )
    .await
}

/// Execute like [`execute`] with equal jitter in `[max(1 ns, backoff / 2), backoff]`.
/// `sample` must be non-blocking and independently seeded per execution; `RetryAfter` acts as
/// a post-jitter floor. Cancellation or expiry yields [`RetryError::Interrupted`] even on `Ok`.
pub async fn execute_with_jitter<T, E, F, Fut, C, S>(
    context: &OperationContext,
    operation: &'static str,
    safety: ReplaySafety,
    policy: &RetryPolicy,
    mut sample: S,
    factory: F,
    classify: C,
) -> Result<T, RetryError<E>>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: FnMut(&E) -> RetryDecision,
    S: FnMut() -> u64,
{
    execute_with_delay(
        ExecutionSettings::new(context, operation, safety, policy, None),
        move |delay| equal_jitter(delay, sample()),
        factory,
        classify,
    )
    .await
    .map_err(RetryExecutionError::into_legacy)
}

fn equal_jitter(upper: Duration, sample: u64) -> Duration {
    let lower = (upper / 2).max(Duration::from_nanos(1));
    let width = (upper - lower).as_nanos() + 1;
    // Validated backoffs are at most one year, so this product fits u128 and
    // its scaled nanosecond offset fits u64. Use the full sample range.
    let offset = (u128::from(sample) * width) >> 64;
    lower + Duration::from_nanos(offset as u64)
}

struct ExecutionSettings<'a> {
    context: &'a OperationContext,
    operation: &'static str,
    safety: ReplaySafety,
    policy: &'a RetryPolicy,
    attempt_maximum: Option<Duration>,
}

impl<'a> ExecutionSettings<'a> {
    fn new(
        context: &'a OperationContext,
        operation: &'static str,
        safety: ReplaySafety,
        policy: &'a RetryPolicy,
        attempt_maximum: Option<Duration>,
    ) -> Self {
        Self {
            context,
            operation,
            safety,
            policy,
            attempt_maximum,
        }
    }
}

enum AttemptFailure<E> {
    Application(E),
    Interrupted {
        reason: Interruption,
        returned_error: Option<E>,
    },
    DeadlineExceeded,
}

enum AttemptCompletion<T, E> {
    Returned(Result<T, E>),
    AttemptDeadlineExceeded,
    Interrupted(Interruption, Option<E>),
}

fn attempt_outcome<T, E>(
    result: &Result<AttemptCompletion<T, E>, OperationError<Infallible>>,
) -> Outcome {
    match result {
        Ok(AttemptCompletion::Returned(Ok(_))) => Outcome::Succeeded,
        Ok(AttemptCompletion::Returned(Err(_))) => Outcome::Failed,
        Ok(AttemptCompletion::Interrupted(Interruption::Cancelled, _))
        | Err(OperationError::Interrupted(Interruption::Cancelled)) => Outcome::Cancelled,
        Ok(AttemptCompletion::AttemptDeadlineExceeded)
        | Ok(AttemptCompletion::Interrupted(Interruption::DeadlineExceeded, _))
        | Err(OperationError::Interrupted(Interruption::DeadlineExceeded)) => {
            Outcome::DeadlineExceeded
        }
        Err(OperationError::Failed(never)) => match *never {},
    }
}

async fn run_attempt<T, E, F, Fut>(
    settings: &ExecutionSettings<'_>,
    attempts: &mut u32,
    factory: &mut F,
) -> Result<T, AttemptFailure<E>>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let attempt_context = settings
        .attempt_maximum
        .map(|maximum| settings.context.scoped_child_with_maximum(maximum));
    let attempt_context = attempt_context.as_ref().unwrap_or(settings.context);
    let attempt_deadline_is_tighter = attempt_context.deadline() < settings.context.deadline();
    // Count inside the factory, not before run's cancellation preflight. The
    // attempt metric is armed at the same point, so an interruption that wins
    // before the factory runs is not an attempt; a started attempt dropped or
    // unwound before its result records `dropped` or `panicked`.
    let mut attempt_metric = None;
    let result = attempt_context
        .run_retry_attempt(
            settings.operation,
            |scope| {
                *attempts += 1;
                attempt_metric = Some(crate::telemetry::record::AttemptTerminal::new(
                    settings.operation,
                ));
                tracing::debug!(target: "batter", attempt = *attempts, "attempt started");
                let completion_scope = scope.clone();
                let future = factory(Attempt {
                    number: *attempts,
                    context: scope,
                });
                async move {
                    let result = future.await;
                    let completion = match completion_scope.check() {
                        Ok(()) => AttemptCompletion::Returned(result),
                        Err(Interruption::DeadlineExceeded) if attempt_deadline_is_tighter => {
                            // Destroy any discarded late value or error inside the attempt's
                            // span and captured dispatcher before terminal metrics finish.
                            drop(result);
                            AttemptCompletion::AttemptDeadlineExceeded
                        }
                        Err(reason) => AttemptCompletion::Interrupted(reason, result.err()),
                    };
                    Ok::<_, Infallible>(completion)
                }
            },
            attempt_outcome,
        )
        .await;
    if let Some(metric) = &mut attempt_metric {
        metric.finish(attempt_outcome(&result));
    }
    match result {
        Ok(AttemptCompletion::Returned(Ok(value))) => Ok(value),
        Ok(AttemptCompletion::Returned(Err(error))) => Err(AttemptFailure::Application(error)),
        Ok(AttemptCompletion::AttemptDeadlineExceeded) => Err(AttemptFailure::DeadlineExceeded),
        Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
            if attempt_deadline_is_tighter =>
        {
            Err(AttemptFailure::DeadlineExceeded)
        }
        Ok(AttemptCompletion::Interrupted(reason, returned_error)) => {
            Err(AttemptFailure::Interrupted {
                reason,
                returned_error,
            })
        }
        Err(OperationError::Interrupted(reason)) => Err(AttemptFailure::Interrupted {
            reason,
            returned_error: None,
        }),
        Err(OperationError::Failed(never)) => match never {},
    }
}

async fn execute_with_delay<T, E, F, Fut, C, D>(
    settings: ExecutionSettings<'_>,
    delay_for: D,
    factory: F,
    classify: C,
) -> Result<T, RetryExecutionError<E>>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: FnMut(&E) -> RetryDecision,
    D: FnMut(Duration) -> Duration,
{
    // Keep the guard outside the future that owns retained errors and callbacks.
    // Await destroys that future before finish, including on cancellation/unwind.
    let mut terminal = crate::telemetry::record::RetryTerminal::new(settings.operation);
    let result = execute_loop(settings, delay_for, factory, classify).await;
    terminal.finish(&result);
    result
}

async fn execute_loop<T, E, F, Fut, C, D>(
    settings: ExecutionSettings<'_>,
    mut delay_for: D,
    mut factory: F,
    mut classify: C,
) -> Result<T, RetryExecutionError<E>>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: FnMut(&E) -> RetryDecision,
    D: FnMut(Duration) -> Duration,
{
    let mut attempts = 0;
    let mut last_error = None;
    loop {
        if let Err(reason) = settings.context.check() {
            break Err(RetryExecutionError::Interrupted {
                attempts,
                reason,
                last_error,
            });
        }
        let error = match run_attempt(&settings, &mut attempts, &mut factory).await {
            Ok(value) => break Ok(value),
            Err(AttemptFailure::DeadlineExceeded) => {
                break Err(RetryExecutionError::AttemptDeadlineExceeded {
                    attempts,
                    last_error,
                });
            }
            Err(AttemptFailure::Interrupted {
                reason,
                returned_error,
            }) => {
                break Err(RetryExecutionError::Interrupted {
                    attempts,
                    reason,
                    last_error: returned_error.or(last_error),
                });
            }
            Err(AttemptFailure::Application(error)) => error,
        };
        if settings.safety == ReplaySafety::Never {
            break Err(RetryExecutionError::Stopped {
                attempts,
                reason: StopReason::ReplayForbidden,
                error,
            });
        }
        let decision = classify(&error);
        if decision == RetryDecision::Stop {
            break Err(RetryExecutionError::Stopped {
                attempts,
                reason: StopReason::NotRetryable,
                error,
            });
        }
        if attempts >= settings.policy.max_attempts {
            break Err(RetryExecutionError::Stopped {
                attempts,
                reason: StopReason::AttemptsExhausted,
                error,
            });
        }
        if let Err(reason) = settings.context.check() {
            break Err(RetryExecutionError::Interrupted {
                attempts,
                reason,
                last_error: Some(error),
            });
        }
        let backoff = delay_for(settings.policy.delay(attempts));
        let delay = match decision {
            RetryDecision::RetryAfter(provider) => backoff.max(provider),
            _ => backoff,
        };
        if delay >= settings.context.remaining() {
            break Err(RetryExecutionError::Stopped {
                attempts,
                reason: StopReason::InsufficientBudget,
                error,
            });
        }
        last_error = Some(error);
        tracing::debug!(target: "batter", attempt = attempts, delay_ms = delay.as_secs_f64() * 1_000.0, "retry scheduled");
        match settings
            .context
            .run_internal("batter.retry.backoff", |_| async {
                tokio::time::sleep(delay).await;
                Ok::<(), Infallible>(())
            })
            .await
        {
            Ok(()) => {}
            Err(OperationError::Interrupted(reason)) => {
                break Err(RetryExecutionError::Interrupted {
                    attempts,
                    reason,
                    last_error,
                });
            }
            Err(OperationError::Failed(never)) => match never {},
        }
    }
}
