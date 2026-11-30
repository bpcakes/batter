//! `send_decided_in`: the decision's context ends at the exchange deadline
//! under the caller's cancellation, and its scope ends with the decision.
//!
//! Each test prepares its request before its context's budget starts.
#![cfg(feature = "operation")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_core::operation::{
    Interruption, OperationContext, OperationError, OperationOwner, RootDeadline,
};
use batter_outbound_http::{
    DecidedExchange, Handed, NotAsked, PreparedRequest, RESERVE, StartRefusal, UnknownReason,
    UnsentReason, Verdict, http::Method,
};
use peer::{Peer, Step, assert_within_reserve, limit, millis, write};
use std::{
    convert::Infallible,
    future::{pending, poll_fn},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};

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

/// Where a decision leaves a clone of the context it was given.
type Kept = Arc<Mutex<Option<OperationContext>>>;

fn kept(slot: &Kept) -> OperationContext {
    slot.lock().unwrap().clone().expect("the decision ran")
}

/// The exchange ended, the peer closed its side, and not one request byte
/// reached it: no complete request and no abandoned partial one.
async fn assert_no_request(peer: &Peer) {
    peer.wait_closed(1).await;
    assert!(peer.requests().is_empty(), "{:?}", peer.requests());
    assert!(peer.partial().is_empty(), "partial: {:?}", peer.partial());
}

#[tokio::test]
async fn the_decision_context_ends_at_the_exchange_deadline_under_the_callers_cancellation() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let outcome = request
        .send_decided_in(operation.context(), limit(1024), async |decision| {
            Verdict::<_, ()>::Allow((decision.deadline(), decision.check()))
        })
        .await;
    let DecidedExchange::Handed((deadline, check), Handed::Responded(response)) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(deadline, operation.context().deadline() - RESERVE);
    assert_eq!(check, Ok(()));
    assert_eq!(response.body().complete().unwrap(), "ok");
    peer.single_request().await;
}

/// The context form is Send, so a worker can spawn it with a cloned context.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_context_form_runs_on_a_spawned_task() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let context = operation.context().clone();
    let exchange = tokio::spawn(async move {
        let outcome = request
            .send_decided_in(&context, limit(1024), async |decision| {
                let read = decision
                    .run("example.read", |_| async { Ok::<_, Infallible>(()) })
                    .await;
                match read {
                    Ok(()) => Verdict::Allow(()),
                    Err(_) => Verdict::Refuse(()),
                }
            })
            .await;
        outcome.label()
    });
    assert_eq!(exchange.await.unwrap(), "handed.responded");
    peer.single_request().await;
}

#[tokio::test]
async fn the_decisions_own_run_stops_at_the_exchange_deadline() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(millis(600));
    let outcome = request
        .send_decided_in(operation.context(), limit(1024), async |decision| {
            let read = decision
                .run("example.read", |_| pending::<Result<(), Infallible>>())
                .await;
            match read {
                Ok(()) => Verdict::Allow(()),
                Err(OperationError::Interrupted(interruption)) => Verdict::Refuse(interruption),
                Err(OperationError::Failed(never)) => match never {},
            }
        })
        .await;
    assert_within_reserve(operation.context().deadline(), Instant::now());
    // The decision's own deadline and the exchange's are the same instant.
    // If the decision observed it first, its verdict is reported; if the
    // exchange's timer was seen while the decision was still pending, the
    // decision was dropped. Both are documented, and neither sends.
    assert!(
        matches!(
            &outcome,
            DecidedExchange::Refused(Interruption::DeadlineExceeded, _)
        ) || matches!(&outcome, DecidedExchange::Undecided(undecided) if undecided.reason() == StartRefusal::DeadlineTooClose),
        "{outcome:?}"
    );
    assert!(outcome.proves_unsent());
    assert_eq!(operation.context().check(), Ok(()));
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn a_decision_that_observes_cancellation_is_reported_with_its_verdict() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (started, decision_started) = oneshot::channel();
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), async move |decision| {
            started.send(()).unwrap();
            decision.cancelled().await;
            Verdict::<(), _>::Refuse("cancelled")
        }),
        async {
            decision_started.await.unwrap();
            operation.cancel();
        },
    );
    assert!(
        matches!(outcome, DecidedExchange::Refused("cancelled", _)),
        "{outcome:?}"
    );
    assert_no_request(&peer).await;
}

/// The gate checks the caller's cancellation after the verdict, so an allow
/// verdict returned after the decision saw the cancellation is not handed off.
#[tokio::test]
async fn an_allow_verdict_after_observed_cancellation_is_not_handed_off() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (started, decision_started) = oneshot::channel();
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), async move |decision| {
            started.send(()).unwrap();
            decision.cancelled().await;
            Verdict::<_, ()>::Allow("grant")
        }),
        async {
            decision_started.await.unwrap();
            operation.cancel();
        },
    );
    assert!(
        matches!(&outcome, DecidedExchange::AllowedUnsent("grant", unsent) if unsent.reason() == UnsentReason::Cancelled),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "allowed_unsent.cancelled");
    assert_no_request(&peer).await;
}

/// The decision's context observes the caller's cancellation. Its own scope
/// ending is shown under stops that leave the caller's context alone.
#[tokio::test]
async fn cancellation_while_deciding_is_undecided_and_reaches_the_decision_context() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let slot = Kept::default();
    let keep = slot.clone();
    let (started, decision_started) = oneshot::channel();
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), async move |decision| {
            keep.lock().unwrap().replace(decision);
            started.send(()).unwrap();
            pending::<Verdict<(), ()>>().await
        }),
        async {
            decision_started.await.unwrap();
            operation.cancel();
        },
    );
    assert!(
        matches!(&outcome, DecidedExchange::Undecided(undecided) if undecided.reason() == StartRefusal::Cancelled),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "undecided.cancelled");
    assert_eq!(kept(&slot).check(), Err(Interruption::Cancelled));
    assert_no_request(&peer).await;
}

/// The exchange deadline drops a pending decision without cancelling the
/// caller. The decision's scope is still cancelled, not merely expired.
#[tokio::test]
async fn the_decision_scope_is_cancelled_when_the_deadline_drops_the_decision() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(millis(600));
    let slot = Kept::default();
    let keep = slot.clone();
    let outcome = request
        .send_decided_in(operation.context(), limit(1024), async move |decision| {
            keep.lock().unwrap().replace(decision);
            pending::<Verdict<(), ()>>().await
        })
        .await;
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    // Past its deadline an uncancelled scope reports DeadlineExceeded;
    // Cancelled shows the library ended it.
    assert_eq!(kept(&slot).check(), Err(Interruption::Cancelled));
    assert_ne!(operation.context().check(), Err(Interruption::Cancelled));
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn the_decision_scope_is_cancelled_when_the_decision_returns() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let slot = Kept::default();
    let keep = slot.clone();
    let outcome = request
        .send_decided_in(operation.context(), limit(1024), async move |decision| {
            keep.lock().unwrap().replace(decision);
            Verdict::<(), _>::Refuse("revoked")
        })
        .await;
    assert!(
        matches!(outcome, DecidedExchange::Refused("revoked", _)),
        "{outcome:?}"
    );
    assert_eq!(kept(&slot).check(), Err(Interruption::Cancelled));
    // The scope belonged to the decision; the caller's context is untouched.
    assert_eq!(operation.context().check(), Ok(()));
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn dropping_the_exchange_while_deciding_cancels_the_decision_scope() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let slot = Kept::default();
    let keep = slot.clone();
    let started = Arc::new(AtomicBool::new(false));
    let seen = started.clone();
    {
        let mut exchange = pin!(request.send_decided_in(
            operation.context(),
            limit(1024),
            async move |decision| {
                keep.lock().unwrap().replace(decision);
                seen.store(true, Ordering::SeqCst);
                pending::<Verdict<(), ()>>().await
            },
        ));
        poll_fn(|cx| {
            assert!(exchange.as_mut().poll(cx).is_pending(), "finished early");
            if started.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        assert_eq!(
            kept(&slot).check(),
            Ok(()),
            "the scope ended while deciding"
        );
    }
    assert_eq!(kept(&slot).check(), Err(Interruption::Cancelled));
    assert_eq!(operation.context().check(), Ok(()));
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn a_cancelled_context_never_invokes_the_decision() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let invoked = AtomicBool::new(false);
    let operation = owner(Duration::from_secs(5));
    operation.cancel();
    let outcome = effect(&peer)
        .send_decided_in(operation.context(), limit(1024), async |_| {
            invoked.store(true, Ordering::SeqCst);
            Verdict::<(), ()>::Allow(())
        })
        .await;
    assert!(
        matches!(&outcome, DecidedExchange::NotAsked(NotAsked::NotStarted(refusal)) if refusal.reason() == StartRefusal::Cancelled),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "not_asked.cancelled");
    assert!(!invoked.load(Ordering::SeqCst));
    peer.assert_untouched().await;
}

#[tokio::test]
async fn cancellation_takes_precedence_over_an_expired_deadline() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let expired = OperationOwner::at(RootDeadline::at(Instant::now()));
    let allow = async |_| Verdict::<(), ()>::Allow(());
    let outcome = effect(&peer)
        .send_decided_in(expired.context(), limit(1024), allow)
        .await;
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    expired.cancel();
    let outcome = effect(&peer)
        .send_decided_in(expired.context(), limit(1024), allow)
        .await;
    assert_eq!(outcome.label(), "not_asked.cancelled", "{outcome:?}");
    peer.assert_untouched().await;
}

#[tokio::test]
async fn cancellation_after_handoff_is_handed_and_unknown() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), async |_| {
            Verdict::<_, ()>::Allow("grant")
        }),
        async {
            peer.wait_requests(1).await;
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
    assert_eq!(outcome.label(), "handed.unknown.cancelled");
    peer.single_request().await;
}
