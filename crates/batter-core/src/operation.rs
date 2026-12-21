//! Total deadlines and cancellation without a universal application error.

mod owner;
mod phased;
mod resolved;
mod tracked;

/// Adapter-facing execution seams with caller-owned lifetime obligations.
pub mod low_level {
    pub use super::phased::scoped::{ScopedPhaseResult, ScopedPhases, drive_phases};
    pub use super::resolved::{ResolvedOutcome, run_resolved_value};
}

pub use tracked::{NotStarted, TrackedOperationError};

pub use phased::{
    FailedPhasedReport, FinalizationScope, PhaseAction, PhaseFailure, PhaseOutcome, PhasedFailure,
    PhasedObserver, PhasedOperation, PhasedReport, PhasedSuccess, RunningPhasedOperation,
};

pub use owner::{OperationOwner, RootDeadline};

use std::{future::Future, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::{
    ConfigurationError,
    telemetry::{Boundary, Observation, Outcome},
    validation,
};

/// Why an execution boundary stopped polling its work.
/// Neither variant establishes whether external effects already happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Interruption {
    /// Cancellation was requested.
    #[error("operation cancelled; external outcome may be unknown")]
    Cancelled,
    /// Its total deadline expired.
    #[error("operation deadline exceeded; external outcome may be unknown")]
    DeadlineExceeded,
}

/// Application failure and execution interruption remain distinct.
#[derive(Debug, thiserror::Error)]
pub enum OperationError<E> {
    /// Original application failure, not converted to an opaque message.
    #[error("operation failed")]
    Failed(#[source] E),
    /// The future was dropped at an execution boundary.
    #[error(transparent)]
    Interrupted(#[from] Interruption),
}

/// Shared deadline and cancellation lineage without cancellation authority.
/// Children inherit deadline and cancellation; dropping a context does not cancel clones.
///
/// ```compile_fail,E0624
/// use batter_core::operation::OperationContext;
/// fn cannot_cancel(context: OperationContext) { context.clone().cancel(); }
/// ```
///
/// ```compile_fail,E0599
/// use batter_core::operation::OperationContext;
/// let unrelated = OperationContext::new(std::time::Duration::from_secs(1));
/// ```
///
/// ```compile_fail,E0624
/// use batter_core::operation::OperationContext;
/// let unrelated = OperationContext::at(tokio::time::Instant::now());
/// ```
///
/// ```compile_fail,E0624
/// use batter_core::operation::OperationContext;
/// let token = tokio_util::sync::CancellationToken::new();
/// let unrelated = OperationContext::under(tokio::time::Instant::now(), &token);
/// ```
#[derive(Clone, Debug)]
pub struct OperationContext {
    deadline: Instant,
    cancellation: CancellationToken,
}

/// Lower-level sibling work and finalization contexts sharing one total deadline;
/// prefer [`PhasedOperation`] for library-owned sequencing. Cancelling work leaves
/// finalization active, parent cancellation cancels both, and callers must await finalization.
#[derive(Debug)]
pub struct OperationPhases {
    work: OperationContext,
    finalization: OperationContext,
}

impl OperationPhases {
    /// Validate a positive, clock-representable finalization reserve of at most one year.
    /// Phase creation still checks that the current deadline leaves work time.
    ///
    /// ```
    /// use batter_core::operation::OperationPhases;
    /// use std::time::Duration;
    /// OperationPhases::validate_reserve(Duration::from_millis(200))?;
    /// assert!(OperationPhases::validate_reserve(Duration::MAX).is_err());
    /// # Ok::<(), batter_core::ConfigurationError>(())
    /// ```
    pub fn validate_reserve(reserve: Duration) -> Result<(), ConfigurationError> {
        validation::positive(reserve, "finalization reserve").map(|_| ())
    }

    /// Explicitly cancel the work phase, leaving its finalization sibling active.
    pub fn cancel_work(&self) {
        self.work.cancel();
    }

    /// Shortened context for admission, attempts, backoff, and other work.
    pub fn work(&self) -> &OperationContext {
        &self.work
    }

    /// Sibling finalization context bounded by the original total deadline.
    /// Still usable after work errors or expires, unless the parent was cancelled.
    pub fn finalization(&self) -> &OperationContext {
        &self.finalization
    }
}

impl OperationContext {
    pub(crate) fn scoped_child(&self) -> Self {
        Self::under(self.deadline, &self.cancellation)
    }

    pub(crate) fn scoped_child_with_maximum(&self, maximum: Duration) -> Self {
        let requested = Instant::now()
            .checked_add(maximum)
            // A requested deadline beyond Instant's range is later than the
            // already representable parent deadline, so the parent wins.
            .unwrap_or(self.deadline);
        Self::under(self.deadline.min(requested), &self.cancellation)
    }

    pub(crate) fn at(deadline: Instant) -> Self {
        Self {
            deadline,
            cancellation: CancellationToken::new(),
        }
    }

    pub(crate) fn under(deadline: Instant, parent: &CancellationToken) -> Self {
        Self {
            deadline,
            cancellation: parent.child_token(),
        }
    }

    /// Create a child [`OperationOwner`] inheriting cancellation, capped at `maximum` from now
    /// or this deadline. Returns [`ConfigurationError`] if zero, over 1 year, or unrepresentable.
    ///
    /// ```
    /// # use batter_core::operation::OperationOwner;
    /// # use std::time::Duration;
    /// # fn example() -> Result<(), batter_core::ConfigurationError> {
    /// let parent = OperationOwner::new(Duration::from_secs(2))?.into_context();
    /// let child = parent.child(Duration::from_secs(1))?.into_context();
    /// assert!(child.deadline() <= parent.deadline());
    /// # Ok(())
    /// # }
    /// # example().unwrap();
    /// ```
    pub fn child(&self, maximum: Duration) -> Result<OperationOwner, ConfigurationError> {
        validation::positive(maximum, "child budget")?;
        Ok(OperationOwner {
            context: self.scoped_child_with_maximum(maximum),
        })
    }

    /// Create a child owner inheriting cancellation and bounded by `min(deadline, self.deadline)`.
    /// A past or current `deadline` yields an already-expired child.
    ///
    /// ```
    /// use batter_core::operation::OperationOwner;
    /// use std::time::Duration;
    /// use tokio::time::Instant;
    /// let parent = OperationOwner::new(Duration::from_secs(10))?;
    /// let deadline = Instant::now() + Duration::from_secs(1);
    /// let child = parent.context().child_until(deadline);
    /// assert_eq!(child.context().deadline(), parent.context().deadline().min(deadline));
    /// # Ok::<(), batter_core::ConfigurationError>(())
    /// ```
    pub fn child_until(&self, deadline: Instant) -> OperationOwner {
        OperationOwner {
            context: Self::under(self.deadline.min(deadline), &self.cancellation),
        }
    }

    /// Reserve `reserve` before this deadline for manual finalization; prefer [`PhasedOperation`].
    /// Requires positive remaining work time when called; callers must explicitly await
    /// finalization after work (this is not cancellation-shielded or async `Drop`).
    pub fn reserve_finalization(
        &self,
        reserve: Duration,
    ) -> Result<OperationPhases, ConfigurationError> {
        OperationPhases::validate_reserve(reserve)?;
        self.phases_before(reserve)
    }

    /// Zero-reserve form of [`Self::reserve_finalization`]; both phases share this deadline.
    /// Requires positive time remaining when called; cancelling work leaves finalization active.
    ///
    /// ```
    /// use batter_core::operation::{Interruption, OperationOwner};
    /// use std::time::Duration;
    ///
    /// let owner = OperationOwner::new(Duration::from_secs(1))?;
    /// let phases = owner.context().split_finalization()?;
    /// assert_eq!(phases.work().deadline(), owner.context().deadline());
    /// phases.cancel_work();
    /// assert_eq!(phases.work().check(), Err(Interruption::Cancelled));
    /// assert!(phases.finalization().check().is_ok());
    /// # Ok::<(), batter_core::ConfigurationError>(())
    /// ```
    pub fn split_finalization(&self) -> Result<OperationPhases, ConfigurationError> {
        self.phases_before(Duration::ZERO)
    }

    fn phases_before(&self, reserve: Duration) -> Result<OperationPhases, ConfigurationError> {
        let work_deadline = self
            .deadline
            .checked_sub(reserve)
            .filter(|deadline| *deadline > Instant::now())
            .ok_or(ConfigurationError::InvalidReserve)?;
        Ok(OperationPhases {
            work: Self::under(work_deadline, &self.cancellation),
            finalization: Self::under(self.deadline, &self.cancellation),
        })
    }

    /// Absolute runtime deadline; not a serializable wall-clock timestamp.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Remaining total budget, including queue waits and retry sleeps.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub(crate) fn cancel(&self) {
        self.cancellation.cancel();
    }

    /// Wait for cancellation. Deadline expiration is checked separately by run.
    pub async fn cancelled(&self) {
        self.cancellation.cancelled().await;
    }

    /// Check the boundary before starting additional work.
    pub fn check(&self) -> Result<(), Interruption> {
        if self.cancellation.is_cancelled() {
            Err(Interruption::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Interruption::DeadlineExceeded)
        } else {
            Ok(())
        }
    }

    /// Run a future in a child cancellation scope (cancelled on any exit, not joined).
    /// Skips invoking the factory if already cancelled or expired; precedence on ties is
    /// cancellation > deadline > completion, and panics propagate.
    pub async fn run<T, E, F, Fut>(
        &self,
        operation: &'static str,
        factory: F,
    ) -> Result<T, OperationError<E>>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        self.observed(
            operation,
            factory,
            |result| result,
            operation_outcome,
            Boundary::Operation,
        )
        .await
    }

    pub(crate) fn run_internal<T, E, F, Fut>(
        &self,
        operation: &'static str,
        factory: F,
    ) -> impl Future<Output = Result<T, OperationError<E>>>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        self.observed(
            operation,
            factory,
            |result| result,
            operation_outcome,
            Boundary::Internal,
        )
    }

    /// Run a future and synchronously classify retained evidence via `resolve` before telemetry.
    /// `resolve` runs once on completion, cancellation, or deadline without extending the budget;
    /// dropping the outer future skips `resolve` and records `dropped`.
    ///
    /// ```
    /// use batter_core::operation::{OperationContext, OperationError};
    /// use std::sync::{Arc, Mutex};
    /// use std::time::Duration;
    ///
    /// # async fn example() {
    /// let context = batter_core::operation::OperationOwner::new(Duration::from_secs(1)).unwrap().into_context();
    /// let retained = Arc::new(Mutex::new(None));
    /// let inside = retained.clone();
    /// let result = context
    ///     .run_resolved(
    ///         "example.commit",
    ///         move |scope| async move {
    ///             *inside.lock().unwrap() = Some(Ok::<_, &'static str>(42));
    ///             // Retained evidence can resolve a later interruption.
    ///             std::future::pending::<Result<(), &'static str>>().await
    ///         },
    ///         move |boundary| match retained.lock().unwrap().take() {
    ///             Some(result) => result.map_err(OperationError::Failed),
    ///             None => boundary.map(|()| unreachable!()),
    ///         },
    ///     )
    ///     .await;
    /// assert_eq!(result.unwrap(), 42);
    /// # }
    /// ```
    pub async fn run_resolved<T, E, U, R, F, Fut, Resolve>(
        &self,
        operation: &'static str,
        factory: F,
        resolve: Resolve,
    ) -> Result<U, OperationError<R>>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        Resolve: FnOnce(Result<T, OperationError<E>>) -> Result<U, OperationError<R>>,
    {
        self.observed(
            operation,
            factory,
            resolve,
            operation_outcome,
            Boundary::Operation,
        )
        .await
    }

    pub(crate) fn run_retry_attempt<T, E, F, Fut>(
        &self,
        operation: &'static str,
        factory: F,
        outcome: fn(&Result<T, OperationError<E>>) -> Outcome,
    ) -> impl Future<Output = Result<T, OperationError<E>>>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        self.observed(
            operation,
            factory,
            |result| result,
            outcome,
            Boundary::Internal,
        )
    }

    fn observed<T, E, U, R, F, Fut, Resolve>(
        &self,
        operation: &'static str,
        factory: F,
        resolve: Resolve,
        outcome: fn(&Result<U, OperationError<R>>) -> Outcome,
        boundary: Boundary,
    ) -> impl Future<Output = Result<U, OperationError<R>>>
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        Resolve: FnOnce(Result<T, OperationError<E>>) -> Result<U, OperationError<R>>,
    {
        crate::scoped_dispatch::scope(self.run_inner(
            operation,
            factory,
            |result| resolve(result.map_err(TrackedOperationError::into_untracked)),
            outcome,
            boundary,
        ))
    }

    async fn run_inner<T, E, O, F, Fut, Resolve>(
        &self,
        operation: &'static str,
        factory: F,
        resolve: Resolve,
        outcome: fn(&O) -> Outcome,
        boundary: Boundary,
    ) -> O
    where
        F: FnOnce(OperationContext) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        Resolve: FnOnce(Result<T, TrackedOperationError<E>>) -> O,
    {
        let mut observation = Observation::new(operation, boundary);
        let span = observation.context();
        let scope = Self::under(self.deadline, &self.cancellation);
        let cancellation = scope.cancellation.clone();
        let _cancel_on_exit = cancellation.clone().drop_guard();
        let result = async move {
            let mut started = false;
            let boundary = async {
                self.check()?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        Err(OperationError::Interrupted(Interruption::Cancelled))
                    }
                    _ = tokio::time::sleep_until(self.deadline) => {
                        Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
                    }
                    result = async {
                        started = true;
                        factory(scope).await
                    } => {
                        result.map_err(OperationError::Failed)
                    }
                }
            }
            .await;
            resolve(boundary.map_err(|error| match error {
                OperationError::Failed(error) => TrackedOperationError::Failed(error),
                OperationError::Interrupted(reason) if !started => {
                    TrackedOperationError::NotStarted(NotStarted { reason })
                }
                OperationError::Interrupted(reason) => TrackedOperationError::Interrupted(reason),
            }))
        }
        .instrument(span)
        .await;
        observation.finish(outcome(&result));
        result
    }
}

fn operation_outcome<T, E>(result: &Result<T, OperationError<E>>) -> Outcome {
    match result {
        Ok(_) => Outcome::Succeeded,
        Err(OperationError::Failed(_)) => Outcome::Failed,
        Err(OperationError::Interrupted(Interruption::Cancelled)) => Outcome::Cancelled,
        Err(OperationError::Interrupted(Interruption::DeadlineExceeded)) => {
            Outcome::DeadlineExceeded
        }
    }
}
