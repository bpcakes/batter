use super::{Admission, AdmissionError, Bulkhead};
use crate::{
    PanicPayload,
    operation::{Interruption, OperationContext, OperationError},
};
use std::{convert::Infallible, fmt, panic::AssertUnwindSafe};
use tokio::{sync::OwnedSemaphorePermit, task::JoinError};
use tracing::{Dispatch, Span};

/// Why [`Bulkhead::run_blocking`] did not return the closure's value; application errors stay
/// in `Ok(Err(error))`. Variants are intentionally exhaustive (distinguishing unstarted from
/// still-running work), and formatting never inspects a retained panic payload.
///
/// ```compile_fail,E0277
/// use batter_core::{admission::BlockingError, operation::OperationContext};
///
/// fn check(context: &OperationContext) -> Result<(), BlockingError> {
///     context.check()?;
///     Ok(())
/// }
/// ```
///
/// ```compile_fail,E0277
/// use batter_core::{
///     admission::{Admission, BlockingError, Bulkhead},
///     operation::OperationContext,
/// };
///
/// async fn admit(bulkhead: &Bulkhead, context: &OperationContext) -> Result<(), BlockingError> {
///     bulkhead.run(context, Admission::Reject, "example.work", |_| async { Ok::<_, ()>(()) }).await?;
///     Ok(())
/// }
/// ```
#[derive(thiserror::Error)]
pub enum BlockingError {
    /// Admission was refused or interrupted before handoff; the closure was destroyed uncalled and
    /// used no bulkhead capacity.
    #[error("blocking work was not admitted and never started")]
    NotAdmitted(#[source] AdmissionError),
    /// The closure was admitted and handed to Tokio, then destroyed unstarted because the runtime
    /// was shutting down; its permit was released.
    #[error("blocking work was dropped unstarted because its runtime is shutting down")]
    NotStarted,
    /// Wait ended by cancellation or deadline after Tokio handoff; the closure may still run and
    /// keeps its permit until it returns. External effects are unknown, so do not blindly replay.
    #[error(
        "stopped waiting for blocking work; it may still be running and holds its capacity until it returns"
    )]
    Abandoned(#[source] Interruption),
    /// The closure or its captures panicked; its permit was released after teardown. Retains the
    /// panic payload without exposing it in `Debug` or `Display`.
    #[error("blocking work panicked")]
    Panicked(PanicPayload),
}

impl fmt::Debug for BlockingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAdmitted(error) => f.debug_tuple("NotAdmitted").field(error).finish(),
            Self::NotStarted => f.write_str("NotStarted"),
            Self::Abandoned(reason) => f.debug_tuple("Abandoned").field(reason).finish(),
            Self::Panicked(_) => f.write_str("Panicked(..)"),
        }
    }
}

impl Bulkhead {
    /// Run synchronous `work` on Tokio's blocking pool while holding one bulkhead permit until it
    /// returns and its captures are destroyed. `context` bounds only the wait: interruption or
    /// dropping the future abandons the result without aborting `work`, which keeps its permit
    /// until completion. Panics without a time-enabled Tokio runtime or if thread creation fails.
    ///
    /// ```
    /// use batter_core::{
    ///     BoxError,
    ///     admission::{Admission, BlockingError, Bulkhead, BulkheadCapacity},
    ///     operation::OperationOwner,
    /// };
    /// use std::time::Duration;
    ///
    /// /// Stand-in for CPU-heavy synchronous work such as password hashing.
    /// fn digest(input: &[u8]) -> u64 {
    ///     input.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
    ///         (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    ///     })
    /// }
    ///
    /// async fn checksum(bulkhead: &Bulkhead, input: Vec<u8>) -> Result<u64, BoxError> {
    ///     let context = OperationOwner::new(Duration::from_secs(5))?.into_context();
    ///     // Replaces: let permit = bulkhead.enter(..).await?;
    ///     //           spawn_blocking(move || { let _permit = permit; digest(&input) }).await?
    ///     match bulkhead
    ///         .run_blocking(&context, Admission::Wait, move || digest(&input))
    ///         .await
    ///     {
    ///         Ok(value) => Ok(value),
    ///         // Never ran and used no capacity.
    ///         Err(error @ BlockingError::NotAdmitted(_)) => Err(error.into()),
    ///         // Never ran: the runtime is shutting down.
    ///         Err(error @ BlockingError::NotStarted) => Err(error.into()),
    ///         // Still running and holding its permit; the outcome is unknown,
    ///         // so never replay it automatically.
    ///         Err(error @ BlockingError::Abandoned(_)) => Err(error.into()),
    ///         // The closure, or a capture's destructor, unwound; the permit is
    ///         // free and the payload retained.
    ///         Err(error @ BlockingError::Panicked(_)) => Err(error.into()),
    ///     }
    /// }
    ///
    /// let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    /// let bulkhead = Bulkhead::new(BulkheadCapacity::new(1)?);
    /// let value = runtime.block_on(checksum(&bulkhead, vec![7; 4096]))?;
    /// assert_eq!(value, digest(&[7; 4096]));
    /// // When the value arrives, the closure's permit is already free.
    /// let context = OperationOwner::new(Duration::from_secs(1))?.into_context();
    /// assert!(runtime.block_on(bulkhead.run(&context, Admission::Reject, "example.check", |_| async { Ok::<_, ()>(()) })).is_ok());
    /// # Ok::<(), BoxError>(())
    /// ```
    pub async fn run_blocking<T, F>(
        &self,
        context: &OperationContext,
        admission: Admission,
        work: F,
    ) -> Result<T, BlockingError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        crate::scoped_dispatch::scope(self.run_blocking_scoped(context, admission, work)).await
    }

    async fn run_blocking_scoped<T, F>(
        &self,
        context: &OperationContext,
        admission: Admission,
        work: F,
    ) -> Result<T, BlockingError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        // Outside a Tokio runtime, or on one without its time driver, these
        // panic before any permit, decision or handoff. Building the unpolled
        // `Sleep` only looks the driver up; the wait would otherwise panic
        // after the closure already owned its permit.
        let runtime = tokio::runtime::Handle::current();
        drop(tokio::time::sleep_until(context.deadline()));
        let mut decision = crate::telemetry::record::BulkheadTerminal::new();
        let admitted = self
            .admit(context, admission)
            .await
            .and_then(|permit| recheck(context, permit));
        decision.finish(&admitted);
        let permit = admitted.map_err(BlockingError::NotAdmitted)?;
        // No await until the closure is handed to Tokio: dropping this future
        // can never leave the permit outside the closure.
        let call = BlockingCall::new(work, permit);
        let handle = runtime.spawn_blocking(move || call.run());
        let wait = context.run_internal("batter.blocking_wait", move |_| async move {
            match handle.await {
                Ok(delivered) => delivered
                    .into_outcome()
                    .map_err(|payload| BlockingError::Panicked(PanicPayload::new(payload))),
                Err(error) => Err(join_failure(error)),
            }
        });
        let mut wait = std::pin::pin!(wait);
        // A `Wait` call can reach this point in a later poll made from another
        // context. Build and poll the wait's deadline timer in the runtime
        // checked at first poll, so it cannot panic for lack of a timer after
        // handoff; its deadline then fires only while that runtime is driven.
        // The guard never lives across an await, so the future stays `Send`.
        let waited = std::future::poll_fn(|cx| {
            let _runtime = runtime.enter();
            wait.as_mut().poll(cx)
        })
        .await;
        match waited {
            Ok(value) => Ok(value),
            Err(OperationError::Interrupted(reason)) => Err(BlockingError::Abandoned(reason)),
            Err(OperationError::Failed(error)) => Err(error),
        }
    }
}

// `Wait` can grant a permit after deadline before its timer fires, or race
// cancellation; refuse both before handoff and release the permit here.
fn recheck(
    context: &OperationContext,
    permit: OwnedSemaphorePermit,
) -> Result<OwnedSemaphorePermit, AdmissionError> {
    context.check()?;
    Ok(permit)
}

fn join_failure(error: JoinError) -> BlockingError {
    match error.try_into_panic() {
        Ok(payload) => {
            let payload = match payload.downcast::<Delivered<Infallible>>() {
                Ok(wrapped) => match wrapped.into_outcome() {
                    Ok(never) => match never {},
                    Err(payload) => payload,
                },
                Err(payload) => payload,
            };
            BlockingError::Panicked(PanicPayload::new(payload))
        }
        Err(error) => {
            debug_assert!(
                error.is_cancelled(),
                "a join error without a panic payload is a cancellation"
            );
            BlockingError::NotStarted
        }
    }
}

// The closure handed to Tokio. It owns the permit, which its fields release
// only after `work` and its captures are destroyed.
struct BlockingCall<F> {
    work: Option<F>,
    _permit: OwnedSemaphorePermit,
    dispatch: Dispatch,
    span: Span,
}

impl<F> BlockingCall<F> {
    fn new(work: F, permit: OwnedSemaphorePermit) -> Self {
        Self {
            work: Some(work),
            _permit: permit,
            dispatch: tracing::dispatcher::get_default(Dispatch::clone),
            span: tracing::info_span!(target: "batter", "batter.blocking_work").or_current(),
        }
    }

    fn run<T>(mut self) -> Delivered<T>
    where
        F: FnOnce() -> T,
    {
        let work = self.work.take().expect("blocking work runs at most once");
        // `work` and its captures are destroyed inside `catch_unwind`, so a
        // panic becomes the outcome instead of unwinding into Tokio.
        let outcome = tracing::dispatcher::with_default(&self.dispatch, || {
            self.span
                .in_scope(|| std::panic::catch_unwind(AssertUnwindSafe(work)))
        });
        let delivered = Delivered {
            outcome: Some(outcome),
            dispatch: self.dispatch.clone(),
        };
        // Release the span handle and the permit before Tokio publishes the
        // outcome.
        drop(self);
        delivered
    }
}

impl<F> Drop for BlockingCall<F> {
    fn drop(&mut self) {
        // Runs at the end of `run`, after `work` and its captures are
        // destroyed, and when Tokio destroys the closure unstarted. Releasing
        // `batter.blocking_work` releases its parent through the thread's
        // default dispatcher, so the span, and any unrun `work` inside it, are
        // destroyed under the captured dispatcher. The permit field is
        // released afterwards, also while a rethrown panic unwinds.
        let span = std::mem::replace(&mut self.span, Span::none());
        let work = self.work.take();
        let unwound = tracing::dispatcher::with_default(&self.dispatch, || {
            let unwound = work.and_then(|work| {
                span.in_scope(|| std::panic::catch_unwind(AssertUnwindSafe(|| drop(work))).err())
            });
            drop(span);
            unwound
        });
        if let Some(payload) = unwound {
            // Tokio still receives a panic, wrapped so that a payload nobody
            // takes is destroyed under the captured dispatcher. The hook ran
            // when the capture panicked; `resume_unwind` does not run it again.
            std::panic::resume_unwind(Box::new(Delivered::<Infallible> {
                outcome: Some(Err(payload)),
                dispatch: self.dispatch.clone(),
            }));
        }
    }
}

// On abandoned waits Tokio drops this on a blocking thread with no default
// dispatcher; drop under the captured dispatcher so inner spans close cleanly.
struct Delivered<T> {
    outcome: Option<std::thread::Result<T>>,
    dispatch: Dispatch,
}

impl<T> Delivered<T> {
    fn into_outcome(mut self) -> std::thread::Result<T> {
        self.outcome.take().expect("an outcome is delivered once")
    }
}

impl<T> Drop for Delivered<T> {
    fn drop(&mut self) {
        if let Some(outcome) = self.outcome.take() {
            tracing::dispatcher::with_default(&self.dispatch, || drop(outcome));
        }
    }
}

#[cfg(test)]
mod tests;
