//! Bridge from `batter_core::operation::OperationContext` (feature `operation`).

use crate::{
    decided::{DecidedExchange, NotAsked, Verdict},
    exchange::{Exchange, NotStarted, StartRefusal},
    limits::ResponseLimit,
    request::PreparedRequest,
    send,
};
use batter_core::operation::{Interruption, OperationContext, OperationOwner};
use std::future::Future;
use tokio::time::Instant;

impl PreparedRequest {
    /// Send the request once under `context`'s deadline and cancellation.
    ///
    /// Cancellation before handoff to the connection returns
    /// [`crate::StartRefusal::Cancelled`] without sending. Cancellation after the
    /// handoff returns [`crate::UnknownReason::Cancelled`] while the response
    /// head is still awaited, or [`crate::BodyFailure::Cancelled`] while the body
    /// is still being read; a head or body frame that is ready when the exchange
    /// resumes is kept, so a complete reply is still `Responded`. Otherwise this
    /// behaves like
    /// [`PreparedRequest::send`] with `context.deadline()`: the classification
    /// arrives at least [`crate::RESERVE`] before the context expires, apart from
    /// scheduling delay and any poll that blocks, such as macOS certificate
    /// verification (see the crate's Limits; source-inspected).
    ///
    /// Pass the work phase of a context whose finalization is reserved, and
    /// record the outcome in the finalization phase. `RESERVE` is not a
    /// recording budget, and a cancelled context, including one whose parent
    /// was cancelled, runs no recording step: the dispatch fence the
    /// application wrote before sending is what remains held.
    ///
    /// ```no_run
    /// use batter_outbound_http::{Client, ConnectTimeout, Origin, ResponseLimit, http::Method};
    /// use batter_core::operation::OperationOwner;
    /// use std::time::Duration;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // Build the client once per origin and prepare before the budget starts.
    /// let client = Client::new(
    ///     Origin::https("https://provider.example")?,
    ///     ConnectTimeout::new(Duration::from_secs(5))?,
    /// )?;
    /// let request = client.request(Method::POST, ["v1", "effects"]).prepare()?;
    /// let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
    /// let phases = context.reserve_finalization(Duration::from_millis(500))?;
    /// // The application's durable dispatch fence is written before this send.
    /// let exchange = request
    ///     .send_in(phases.work(), ResponseLimit::new(16 * 1024)?)
    ///     .await;
    /// let label = exchange.label();
    /// phases
    ///     .finalization()
    ///     .run("example.record", |_| async move {
    ///         // Record `label` and settle or hold the fence here.
    ///         let _ = label;
    ///         Ok::<_, std::convert::Infallible>(())
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_in(self, context: &OperationContext, limit: ResponseLimit) -> Exchange {
        if matches!(context.check(), Err(Interruption::Cancelled)) {
            return Exchange::NotStarted(NotStarted::new(StartRefusal::Cancelled));
        }
        send::run(
            self.client,
            self.request,
            context.deadline(),
            limit,
            context.cancelled(),
            || matches!(context.check(), Err(Interruption::Cancelled)),
        )
        .await
    }

    /// Send the request once under `context`, asking `decide` after connection
    /// setup succeeds and immediately before the request is handed to the
    /// connection.
    ///
    /// This is [`PreparedRequest::send_decided`] under `context`'s deadline and
    /// cancellation, as [`PreparedRequest::send_in`] is `send` under them. A
    /// context already cancelled returns `NotAsked` with
    /// [`StartRefusal::Cancelled`] before the deadline is checked.
    ///
    /// `decide` receives a child of `context` whose deadline is the exchange
    /// deadline, `context.deadline()` minus [`crate::RESERVE`], and which is
    /// cancelled with `context`. The decision's own `run` calls and adapter
    /// operations therefore stop where the exchange stops, with no reserve to
    /// recompute. The exchange owns the child scope beside the decision future
    /// and cancels it right after the handoff, or as it returns without one or
    /// is dropped, always before it destroys the decision future: a clone of the
    /// child that the decision kept stays live through the handoff, and state
    /// the decision future still holds when it is destroyed, and any work
    /// waiting on the child, see it cancelled. Cleanup the decision runs inside
    /// its own final poll, such as locals an async block drops as it returns
    /// its verdict, runs while the child is live.
    ///
    /// Cancellation while the decision is pending drops it and returns
    /// [`DecidedExchange::Undecided`] with [`StartRefusal::Cancelled`]. A
    /// decision that observes the cancellation and returns in the same poll is
    /// reported with its verdict, which can no longer be handed off:
    /// [`DecidedExchange::Refused`] or [`DecidedExchange::AllowedUnsent`].
    ///
    /// The child's deadline is the exchange deadline, so a decision that waits
    /// on its own deadline meets the exchange's at the same instant. Either can
    /// be seen first: the decision's verdict is reported when it returned in
    /// that poll, as `Refused` or `AllowedUnsent`, and
    /// [`DecidedExchange::Undecided`] with [`StartRefusal::DeadlineTooClose`]
    /// when the exchange's timer was seen while the decision was still
    /// pending. Neither hands the request off.
    /// After handoff, cancellation returns [`crate::UnknownReason::Cancelled`]
    /// while the response head is still awaited, or
    /// [`crate::BodyFailure::Cancelled`] while the body is still being read, as
    /// for `send_in`; a head or body frame that is ready when the exchange
    /// resumes is kept.
    ///
    /// Pass the work phase of a context whose finalization is reserved, and
    /// record the outcome in the finalization phase.
    ///
    /// ```no_run
    /// use batter_outbound_http::{
    ///     Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, Verdict,
    ///     http::Method,
    /// };
    /// use batter_core::operation::{OperationContext, OperationError, OperationOwner};
    /// use std::{convert::Infallible, time::Duration};
    ///
    /// /// The application's own last read, such as whether a key lease is live.
    /// async fn lease_is_live(context: &OperationContext) -> Result<bool, OperationError<Infallible>> {
    ///     context.run("example.lease", |_| async { Ok::<_, Infallible>(true) }).await
    /// }
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = Client::new(
    ///     Origin::https("https://provider.example")?,
    ///     ConnectTimeout::new(Duration::from_secs(5))?,
    /// )?;
    /// let request = client.request(Method::POST, ["v1", "effects"]).prepare()?;
    /// let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
    /// let phases = context.reserve_finalization(Duration::from_millis(500))?;
    /// // The application's durable dispatch fence is written before this send.
    /// let outcome = request
    ///     .send_decided_in(phases.work(), ResponseLimit::new(16 * 1024)?, async |decision| {
    ///         match lease_is_live(&decision).await {
    ///             Ok(true) => Verdict::Allow(()),
    ///             Ok(false) => Verdict::Refuse("lease expired"),
    ///             Err(_) => Verdict::Refuse("lease unknown"),
    ///         }
    ///     })
    ///     .await;
    /// let label = outcome.label();
    /// let release = outcome.proves_unsent();
    /// phases
    ///     .finalization()
    ///     .run("example.record", |_| async move {
    ///         // Record `label`; release the fence only when `release` holds.
    ///         let _ = (label, release);
    ///         Ok::<_, Infallible>(())
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_decided_in<A, R>(
        self,
        context: &OperationContext,
        limit: ResponseLimit,
        decide: impl AsyncFnOnce(OperationContext) -> Verdict<A, R>,
    ) -> DecidedExchange<A, R> {
        if matches!(context.check(), Err(Interruption::Cancelled)) {
            let refusal = NotStarted::new(StartRefusal::Cancelled);
            return DecidedExchange::NotAsked(NotAsked::NotStarted(refusal));
        }
        // The exchange owns the scope beside the decision future, so the scope
        // ends after the handoff, not when the decision returns. Create the
        // child first and recheck it immediately before invoking `decide` so a
        // cancellation or expiry during `child_until` never runs the factory.
        let start =
            move |exchange_deadline: Instant| start_decision(context, exchange_deadline, decide);
        send::decided::run(
            self.client,
            self.request,
            context.deadline(),
            limit,
            context.cancelled(),
            || matches!(context.check(), Err(Interruption::Cancelled)),
            start,
        )
        .await
    }
}

/// Create the decision's child scope and recheck cancellation on the caller's
/// context plus the child's own cancellation and exchange deadline before
/// invoking `decide`, so a stop visible on either handle returns `NotAsked`
/// without running the application factory.
fn start_decision<A, R>(
    context: &OperationContext,
    exchange_deadline: Instant,
    decide: impl AsyncFnOnce(OperationContext) -> Verdict<A, R>,
) -> Result<(DecisionScope, impl Future<Output = Verdict<A, R>>), StartRefusal> {
    let scope = DecisionScope(context.child_until(exchange_deadline));
    let child = scope.0.context().clone();
    if matches!(context.check(), Err(Interruption::Cancelled)) {
        return Err(StartRefusal::Cancelled);
    }
    match child.check() {
        Ok(()) => Ok((scope, decide(child))),
        Err(Interruption::Cancelled) => Err(StartRefusal::Cancelled),
        Err(Interruption::DeadlineExceeded) => Err(StartRefusal::DeadlineTooClose),
    }
}

/// The decision's child scope, owned by the exchange beside the decision
/// future. The exchange drops it right after the handoff, or as it returns
/// without one or is dropped, before the decision future; dropping it cancels
/// the child and every clone the decision made of it.
struct DecisionScope(OperationOwner);

impl Drop for DecisionScope {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn start_decision_refuses_stopped_child_without_invoking_factory() {
        let owner = OperationOwner::new(Duration::from_secs(10)).unwrap();
        let exchange_deadline = Instant::now() + Duration::from_secs(5);
        owner.cancel();
        let invoked = AtomicBool::new(false);
        let result = start_decision(owner.context(), exchange_deadline, |_| {
            invoked.store(true, Ordering::SeqCst);
            async { Verdict::<(), ()>::Refuse(()) }
        });
        assert_eq!(result.err(), Some(StartRefusal::Cancelled));
        assert!(
            !invoked.load(Ordering::SeqCst),
            "factory ran on cancelled child"
        );

        let live = OperationOwner::new(Duration::from_secs(10)).unwrap();
        let expired_deadline = Instant::now();
        let invoked = AtomicBool::new(false);
        let result = start_decision(live.context(), expired_deadline, |_| {
            invoked.store(true, Ordering::SeqCst);
            async { Verdict::<(), ()>::Refuse(()) }
        });
        assert_eq!(result.err(), Some(StartRefusal::DeadlineTooClose));
        assert!(
            !invoked.load(Ordering::SeqCst),
            "factory ran on expired child"
        );

        live.cancel();
        let invoked = AtomicBool::new(false);
        let result = start_decision(live.context(), expired_deadline, |_| {
            invoked.store(true, Ordering::SeqCst);
            async { Verdict::<(), ()>::Refuse(()) }
        });
        assert_eq!(result.err(), Some(StartRefusal::Cancelled));
        assert!(
            !invoked.load(Ordering::SeqCst),
            "factory ran on cancelled+expired child"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn start_decision_invokes_factory_with_live_child_at_exchange_deadline() {
        let owner = OperationOwner::new(Duration::from_secs(10)).unwrap();
        let exchange_deadline = Instant::now() + Duration::from_secs(5);
        let (scope, decision) = start_decision(
            owner.context(),
            exchange_deadline,
            |child: OperationContext| async move {
                assert_eq!(child.deadline(), exchange_deadline);
                assert!(child.check().is_ok());
                Verdict::<(), ()>::Allow(())
            },
        )
        .unwrap();
        assert!(matches!(decision.await, Verdict::Allow(())));
        drop(scope);
    }
}
