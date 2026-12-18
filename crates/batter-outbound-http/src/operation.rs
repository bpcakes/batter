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
    /// Send once under `context` (aims to finish [`crate::RESERVE`] before its deadline,
    /// best-effort; pass a work-phase context with reserved finalization). Refuses below
    /// `RESERVE + MINIMUM_ATTEMPT`; dropping after handoff forfeits evidence ([`Exchange::Unknown`]).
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

    /// Connect, then await `decide` with a child context expiring [`crate::RESERVE`] early.
    /// Handoff or early return cancels it before dropping `decide`. Check
    /// [`DecidedExchange::proves_unsent`] for stops. Dropping forfeits that evidence.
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
    /// if let DecidedExchange::Handed(_, Handed::Responded(response)) = &outcome {
    ///     let _provider_reply = (response.status(), response.body().as_slice());
    /// }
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
    ///
    /// # Panics
    /// Panics from `decide` propagate.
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
