//! `send_decided_in`: when the decision's child scope ends. The exchange
//! cancels it right after the handoff, or as it returns without one or is
//! dropped, always before it destroys the decision future, and never cancels
//! the caller's context.
#![cfg(feature = "operation")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_core::operation::{Interruption, OperationContext, OperationOwner};
use batter_outbound_http::{
    DecidedExchange, Handed, PreparedRequest, UnknownReason, Verdict, http::Method,
};
use peer::{Peer, Step, limit, millis, write};
use std::{
    future::{Future, pending, poll_fn},
    pin::{Pin, pin},
    sync::{Arc, Mutex, mpsc},
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};
use tokio::sync::oneshot;

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

fn effect(peer: &Peer) -> PreparedRequest {
    peer.client()
        .request(Method::POST, ["v1", "effects"])
        .json(&serde_json::json!({ "effect": "example" }))
        .prepare()
        .expect("a valid request")
}

fn owner(budget: Duration) -> OperationOwner {
    OperationOwner::new(budget).expect("a valid budget")
}

fn hand_over(keep: oneshot::Sender<OperationContext>, decision: OperationContext) {
    keep.send(decision)
        .expect("the test awaits the decision's context");
}

async fn assert_no_request(peer: &Peer) {
    peer.wait_closed(1).await;
    assert!(peer.requests().is_empty(), "{:?}", peer.requests());
    assert!(peer.partial().is_empty(), "partial: {:?}", peer.partial());
    assert_eq!(peer.received(), 0, "request bytes reached the peer");
}

#[derive(Clone, Copy, Debug)]
enum Reply {
    Allow,
    Never,
}

struct Reporting {
    context: OperationContext,
    reply: Reply,
    report: mpsc::Sender<Result<(), Interruption>>,
}

impl Future for Reporting {
    type Output = Verdict<&'static str, ()>;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        match self.reply {
            Reply::Allow => Poll::Ready(Verdict::Allow("grant")),
            Reply::Never => Poll::Pending,
        }
    }
}

impl Drop for Reporting {
    fn drop(&mut self) {
        let _ = self.report.send(self.context.check());
    }
}

fn reporting(
    keep: oneshot::Sender<OperationContext>,
    reply: Reply,
    report: mpsc::Sender<Result<(), Interruption>>,
) -> impl AsyncFnOnce(OperationContext) -> Verdict<&'static str, ()> {
    move |decision: OperationContext| {
        hand_over(keep, decision.clone());
        Reporting {
            context: decision,
            reply,
            report,
        }
    }
}

#[tokio::test]
async fn the_decision_scope_is_cancelled_when_the_deadline_drops_the_decision() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(millis(600));
    let (keep, kept) = oneshot::channel();
    let outcome = request
        .send_decided_in(operation.context(), limit(1024), async move |decision| {
            hand_over(keep, decision);
            pending::<Verdict<(), ()>>().await
        })
        .await;
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    let decision = kept.await.unwrap();
    assert_eq!(decision.check(), Err(Interruption::Cancelled));
    assert_ne!(operation.context().check(), Err(Interruption::Cancelled));
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn the_decision_scope_is_cancelled_when_a_refusal_ends_the_exchange() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (keep, kept) = oneshot::channel();
    let outcome = request
        .send_decided_in(operation.context(), limit(1024), async move |decision| {
            hand_over(keep, decision);
            Verdict::<(), _>::Refuse("revoked")
        })
        .await;
    assert!(
        matches!(outcome, DecidedExchange::Refused("revoked", _)),
        "{outcome:?}"
    );
    assert_eq!(kept.await.unwrap().check(), Err(Interruption::Cancelled));
    assert_eq!(operation.context().check(), Ok(()));
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn the_decision_scope_ends_right_after_an_allowed_request_is_handed_off() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (keep, kept) = oneshot::channel();
    let (report, reports) = mpsc::channel();
    let decide = reporting(keep, Reply::Allow, report);
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), decide),
        async {
            let decision = kept.await.unwrap();
            peer.wait_requests(1).await;
            let scope = decision.check();
            assert_eq!(
                scope,
                Err(Interruption::Cancelled),
                "the scope outlived the handoff"
            );
            assert_eq!(operation.context().check(), Ok(()));
            operation.cancel();
        },
    );
    assert!(
        matches!(
            outcome,
            DecidedExchange::Handed("grant", Handed::Unknown(UnknownReason::Cancelled))
        ),
        "{outcome:?}"
    );
    assert_eq!(
        reports.try_recv(),
        Ok(Err(Interruption::Cancelled)),
        "the decision was destroyed before its scope ended"
    );
    peer.single_request().await;
}

#[tokio::test]
async fn dropping_the_exchange_while_deciding_cancels_the_decision_scope() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (keep, mut kept) = oneshot::channel();
    let (report, reports) = mpsc::channel();
    let decide = reporting(keep, Reply::Never, report);
    let decision = {
        let mut exchange = pin!(request.send_decided_in(operation.context(), limit(1024), decide));
        let decision = poll_fn(|cx| {
            assert!(exchange.as_mut().poll(cx).is_pending(), "finished early");
            Pin::new(&mut kept).poll(cx)
        })
        .await
        .unwrap();
        assert_eq!(decision.check(), Ok(()), "the scope ended while deciding");
        decision
    };
    assert_eq!(decision.check(), Err(Interruption::Cancelled));
    assert_eq!(
        reports.try_recv(),
        Ok(Err(Interruption::Cancelled)),
        "the decision was destroyed before its scope ended"
    );
    assert_eq!(operation.context().check(), Ok(()));
    assert_no_request(&peer).await;
}

struct Observes {
    decision: OperationContext,
    seen: mpsc::Sender<Result<(), Interruption>>,
}

impl Wake for Observes {
    fn wake(self: Arc<Self>) {
        let _ = self.seen.send(self.decision.check());
    }
}

#[test]
fn ending_the_scope_lets_a_descendant_waker_observe_the_decision_context() {
    let (finished, outcome) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            let peer = Peer::start([Step::Read, write(OK)]).await;
            let request = effect(&peer);
            let operation = owner(Duration::from_secs(5));
            let (seen, observations) = mpsc::channel();
            let parked: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>> = Mutex::new(None);
            let parked_by_decision = &parked;
            let outcome = request
                .send_decided_in(operation.context(), limit(1024), async move |decision| {
                    let descendant = decision.child_until(decision.deadline()).into_context();
                    let mut waiter: Pin<Box<dyn Future<Output = ()> + Send>> =
                        Box::pin(async move { descendant.cancelled().await });
                    let waker = Waker::from(Arc::new(Observes { decision, seen }));
                    let registered = waiter.as_mut().poll(&mut Context::from_waker(&waker));
                    assert!(
                        registered.is_pending(),
                        "the descendant was already cancelled"
                    );
                    *parked_by_decision.lock().unwrap() = Some(waiter);
                    Verdict::<_, ()>::Allow("grant")
                })
                .await;
            peer.single_request().await;
            (outcome.label(), observations.try_recv())
        });
        let _ = finished.send(result);
    });
    let (label, observed) = outcome
        .recv_timeout(Duration::from_secs(10))
        .expect("ending the decision scope blocked on a descendant's waker");
    assert_eq!(label, "handed.responded");
    assert_eq!(
        observed,
        Ok(Err(Interruption::Cancelled)),
        "the descendant's waker did not observe the ended scope"
    );
}
