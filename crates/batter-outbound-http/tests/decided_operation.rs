//! `send_decided_in`: the decision's context ends at the exchange deadline
//! under the caller's cancellation, and the exchange ends its scope right
//! after the handoff, or as it returns without one.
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
    future::{Future, pending, poll_fn},
    pin::{Pin, pin},
    sync::atomic::{AtomicBool, Ordering},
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

/// Hand the decision's context to the test. Receiving it shows that the
/// decision was invoked.
fn hand_over(keep: oneshot::Sender<OperationContext>, decision: OperationContext) {
    keep.send(decision)
        .expect("the test awaits the decision's context");
}

/// The exchange ended, the peer closed its side, and not one request byte
/// reached it: no byte read, so no complete request and no partial one.
async fn assert_no_request(peer: &Peer) {
    peer.wait_closed(1).await;
    assert!(peer.requests().is_empty(), "{:?}", peer.requests());
    assert!(peer.partial().is_empty(), "partial: {:?}", peer.partial());
    assert_eq!(peer.received(), 0, "request bytes reached the peer");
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
    let (keep, kept) = oneshot::channel();
    let (outcome, decision) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), async move |decision| {
            hand_over(keep, decision);
            pending::<Verdict<(), ()>>().await
        }),
        async {
            let decision = kept.await.unwrap();
            operation.cancel();
            decision
        },
    );
    assert!(
        matches!(&outcome, DecidedExchange::Undecided(undecided) if undecided.reason() == StartRefusal::Cancelled),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "undecided.cancelled");
    assert_eq!(decision.check(), Err(Interruption::Cancelled));
    assert_no_request(&peer).await;
}

/// The exchange deadline drops a pending decision without cancelling the
/// caller. The decision's scope is still cancelled, not merely expired.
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
    // Past its deadline an uncancelled scope reports DeadlineExceeded;
    // Cancelled shows the library ended it.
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
    // The scope belonged to the decision; the caller's context is untouched.
    assert_eq!(operation.context().check(), Ok(()));
    assert_no_request(&peer).await;
}

/// After an allow verdict the scope ends with the handoff, not with the
/// exchange: while the peer still holds its reply, a context the decision
/// kept is cancelled and the caller's context is live.
#[tokio::test]
async fn the_decision_scope_ends_right_after_an_allowed_request_is_handed_off() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (keep, kept) = oneshot::channel();
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), async move |decision| {
            hand_over(keep, decision);
            Verdict::<_, ()>::Allow("grant")
        }),
        async {
            let decision = kept.await.unwrap();
            // The request reached the peer; the exchange awaits the reply.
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
    peer.single_request().await;
}

#[tokio::test]
async fn dropping_the_exchange_while_deciding_cancels_the_decision_scope() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer);
    let operation = owner(Duration::from_secs(5));
    let (keep, mut kept) = oneshot::channel();
    let decision = {
        let mut exchange = pin!(request.send_decided_in(
            operation.context(),
            limit(1024),
            async move |decision| {
                hand_over(keep, decision);
                pending::<Verdict<(), ()>>().await
            },
        ));
        // Drive the exchange until the decision hands over its context.
        let decision = poll_fn(|cx| {
            assert!(exchange.as_mut().poll(cx).is_pending(), "finished early");
            Pin::new(&mut kept).poll(cx)
        })
        .await
        .unwrap();
        assert_eq!(decision.check(), Ok(()), "the scope ended while deciding");
        decision
        // Leaving this block drops the exchange while it decides.
    };
    assert_eq!(decision.check(), Err(Interruption::Cancelled));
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

/// The lowest instant the clock represents: nothing can be subtracted from it.
fn lowest_instant() -> Instant {
    let mut lowest = Instant::now();
    let mut step = Duration::MAX;
    while !step.is_zero() {
        match lowest.checked_sub(step) {
            Some(earlier) => lowest = earlier,
            None => step /= 2,
        }
    }
    lowest
}

/// The context's cancellation is read before the exchange deadline is
/// derived. At the lowest representable deadline the reserve cannot be
/// subtracted, so an uncancelled context is refused for its deadline, and a
/// cancelled one still reports cancellation without invoking the decision.
#[tokio::test]
async fn cancellation_is_reported_where_no_exchange_deadline_can_be_derived() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let lowest = lowest_instant();
    assert!(
        lowest.checked_sub(RESERVE).is_none(),
        "an earlier instant exists"
    );
    let operation = OperationOwner::at(RootDeadline::at(lowest));
    let allow = async |_| Verdict::<(), ()>::Allow(());
    let outcome = effect(&peer)
        .send_decided_in(operation.context(), limit(1024), allow)
        .await;
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    operation.cancel();
    let invoked = AtomicBool::new(false);
    let recorded = |_| {
        invoked.store(true, Ordering::SeqCst);
        async { Verdict::<(), ()>::Allow(()) }
    };
    let outcome = effect(&peer)
        .send_decided_in(operation.context(), limit(1024), recorded)
        .await;
    assert_eq!(outcome.label(), "not_asked.cancelled", "{outcome:?}");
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
async fn cancellation_during_tls_setup_never_invokes_the_decision() {
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let request = peer
        .tls_client(Duration::from_secs(5))
        .request(Method::POST, ["v1", "effects"])
        .prepare()
        .unwrap();
    let operation = owner(Duration::from_secs(5));
    let invoked = AtomicBool::new(false);
    let recorded = |_| {
        invoked.store(true, Ordering::SeqCst);
        async { Verdict::<(), ()>::Allow(()) }
    };
    let (outcome, ()) = tokio::join!(
        request.send_decided_in(operation.context(), limit(1024), recorded),
        async {
            peer.wait_sniffed(1).await;
            operation.cancel();
        },
    );
    assert!(
        matches!(&outcome, DecidedExchange::NotAsked(NotAsked::NotStarted(refusal)) if refusal.reason() == StartRefusal::Cancelled),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "not_asked.cancelled");
    assert!(
        !invoked.load(Ordering::SeqCst),
        "asked before TLS completed"
    );
    assert_eq!(peer.connections(), 1);
    assert!(peer.requests().is_empty());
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
