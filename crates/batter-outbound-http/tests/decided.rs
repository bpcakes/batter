//! `send_decided`: the application's decision is asked inside the exchange,
//! after connection setup and before handoff.
//!
//! Every request goes to a loopback fault peer that counts connections,
//! complete requests and closes, so each outcome is checked against what
//! reached it.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_outbound_http::{
    Client, ConnectFailure, DecidedExchange, Handed, MINIMUM_ATTEMPT, NotAsked, PreparedRequest,
    RESERVE, StartRefusal, UnknownReason, UnsentReason, Verdict,
    http::{Method, StatusCode},
};
use peer::{Peer, RefusingPort, Step, after, assert_within_reserve, limit, millis, write};
use std::{
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 6\r\n\r\norigin";

fn effect(client: &Client) -> PreparedRequest {
    client
        .request(Method::POST, ["v1", "effects"])
        .json(&serde_json::json!({ "effect": "example" }))
        .prepare()
        .expect("a valid request")
}

/// A decision that records when it is invoked, not when it is first polled,
/// and then allows.
fn recorded(
    invoked: &AtomicBool,
) -> impl AsyncFnOnce(Instant) -> Verdict<&'static str, &'static str> + '_ {
    move |_| {
        invoked.store(true, Ordering::SeqCst);
        async { Verdict::Allow("grant") }
    }
}

/// The exchange ended, the peer closed its side, and no request reached it.
async fn assert_no_request(peer: &Peer) {
    peer.wait_closed(1).await;
    assert_eq!(peer.connections(), 1);
    assert!(peer.requests().is_empty(), "{:?}", peer.requests());
}

#[tokio::test]
async fn entry_refusal_never_invokes_the_decision() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let passed = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("an earlier instant");
    let window = RESERVE + MINIMUM_ATTEMPT - millis(5);
    for deadline in [passed, after(window)] {
        let invoked = AtomicBool::new(false);
        let outcome = effect(&peer.client())
            .send_decided(deadline, limit(1024), recorded(&invoked))
            .await;
        assert!(
            matches!(&outcome, DecidedExchange::NotAsked(NotAsked::NotStarted(refusal)) if refusal.reason() == StartRefusal::DeadlineTooClose),
            "{outcome:?}"
        );
        assert_eq!(outcome.label(), "not_asked.deadline");
        assert!(outcome.proves_unsent());
        assert!(!invoked.load(Ordering::SeqCst), "asked before entry");
    }
    peer.assert_untouched().await;
}

#[tokio::test]
async fn a_refused_connection_never_invokes_the_decision() {
    let mut refusing = RefusingPort::bind().await;
    let invoked = AtomicBool::new(false);
    let outcome = effect(&refusing.client())
        .send_decided(
            after(Duration::from_secs(2)),
            limit(1024),
            recorded(&invoked),
        )
        .await;
    assert!(
        matches!(&outcome, DecidedExchange::NotAsked(NotAsked::NotDispatched(failure)) if failure.failure() == ConnectFailure::Failed),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "not_asked.connect_failed");
    assert!(
        !invoked.load(Ordering::SeqCst),
        "asked without a connection"
    );
    refusing.assert_reserved().await;
}

#[tokio::test]
async fn a_stalled_tls_handshake_never_invokes_the_decision() {
    // The connect timeout ends a handshake that never completes.
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let invoked = AtomicBool::new(false);
    let outcome = effect(&peer.tls_client(millis(300)))
        .send_decided(
            after(Duration::from_secs(3)),
            limit(1024),
            recorded(&invoked),
        )
        .await;
    assert!(
        matches!(&outcome, DecidedExchange::NotAsked(NotAsked::NotDispatched(failure)) if failure.failure() == ConnectFailure::TimedOut),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "not_asked.connect_timeout");
    assert!(
        !invoked.load(Ordering::SeqCst),
        "asked before TLS completed"
    );
    // The exchange deadline ends it while the connect timeout is longer.
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let deadline = after(millis(600));
    let outcome = effect(&peer.tls_client(Duration::from_secs(10)))
        .send_decided(deadline, limit(1024), recorded(&invoked))
        .await;
    assert_within_reserve(deadline, Instant::now());
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert!(
        !invoked.load(Ordering::SeqCst),
        "asked before TLS completed"
    );
}

#[tokio::test]
async fn the_decision_runs_on_the_established_connection_and_an_allowed_request_is_sent_once() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer.client());
    let deadline = after(Duration::from_secs(2));
    let outcome = request
        .send_decided(deadline, limit(1024), async |exchange_deadline| {
            // The connection already exists; no request reaches the peer
            // while the decision runs.
            peer.wait_connections(1).await;
            tokio::time::sleep(millis(50)).await;
            let unsent = peer.requests().is_empty();
            Verdict::<_, ()>::Allow((exchange_deadline, unsent))
        })
        .await;
    assert_eq!(outcome.label(), "handed.responded", "{outcome:?}");
    assert!(!outcome.proves_unsent());
    let DecidedExchange::Handed((exchange_deadline, unsent), Handed::Responded(response)) = outcome
    else {
        unreachable!("checked by the label");
    };
    assert_eq!(exchange_deadline, deadline - RESERVE);
    assert!(unsent, "a request arrived while the decision ran");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.body().complete().unwrap(), "origin");
    let request = peer.single_request().await;
    assert_eq!(request.request_line(), "POST /v1/effects HTTP/1.1");
    assert_eq!(request.body(), br#"{"effect":"example"}"#);
}

#[tokio::test]
async fn a_refusal_sends_no_request() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let outcome = effect(&peer.client())
        .send_decided(after(Duration::from_secs(2)), limit(1024), async |_| {
            Verdict::<(), _>::Refuse("revoked")
        })
        .await;
    assert!(
        matches!(outcome, DecidedExchange::Refused("revoked", _)),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "refused");
    assert!(outcome.proves_unsent());
    assert_no_request(&peer).await;
}

#[tokio::test]
async fn an_allowed_request_without_a_reply_is_handed_and_unknown() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer.client());
    let deadline = after(millis(600));
    let outcome = request
        .send_decided(deadline, limit(1024), async |_| {
            Verdict::<_, ()>::Allow("grant")
        })
        .await;
    assert_within_reserve(deadline, Instant::now());
    assert!(
        matches!(
            outcome,
            DecidedExchange::Handed("grant", Handed::Unknown(UnknownReason::Deadline))
        ),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "handed.unknown.deadline");
    assert!(!outcome.proves_unsent());
    peer.single_request().await;
}

#[tokio::test]
async fn a_decision_pending_at_the_deadline_is_dropped_and_undecided() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer.client());
    let deadline = after(millis(600));
    let alive = Arc::new(AtomicBool::new(true));
    let decision = alive.clone();
    let outcome = request
        .send_decided(deadline, limit(1024), async move |_| {
            let _alive = Alive(decision);
            pending::<Verdict<(), ()>>().await
        })
        .await;
    assert_within_reserve(deadline, Instant::now());
    assert!(
        matches!(&outcome, DecidedExchange::Undecided(undecided) if undecided.reason() == StartRefusal::DeadlineTooClose),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "undecided.deadline");
    assert!(outcome.proves_unsent());
    assert!(
        !alive.load(Ordering::SeqCst),
        "the decision future survived"
    );
    assert_no_request(&peer).await;
}

/// Clears its flag when the decision future that owns it is dropped.
struct Alive(Arc<AtomicBool>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// How the peer ends a connection that carries no request yet.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// It closes at once.
    Close,
    /// It answers before any request, then waits for one.
    Unsolicited,
}

impl Ending {
    fn script(self) -> Vec<Step> {
        match self {
            Self::Close => vec![],
            Self::Unsolicited => vec![
                write("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"),
                Step::Read,
            ],
        }
    }

    /// Wait until the peer has done it.
    async fn observed(self, peer: &Peer) {
        match self {
            Self::Close => peer.wait_closed(1).await,
            Self::Unsolicited => peer.wait_writes(1).await,
        }
    }
}

#[tokio::test]
async fn a_connection_the_peer_ended_while_deciding_is_allowed_but_unsent() {
    for ending in [Ending::Close, Ending::Unsolicited] {
        let peer = Peer::start(ending.script()).await;
        let request = effect(&peer.client());
        let outcome = request
            .send_decided(after(Duration::from_secs(2)), limit(1024), async |_| {
                ending.observed(&peer).await;
                // Let the exchange read what arrived before the verdict.
                tokio::time::sleep(millis(100)).await;
                Verdict::<_, ()>::Allow("grant")
            })
            .await;
        assert!(
            matches!(&outcome, DecidedExchange::AllowedUnsent("grant", unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
            "{ending:?}: {outcome:?}"
        );
        assert_eq!(outcome.label(), "allowed_unsent.connection_ended");
        assert!(outcome.proves_unsent());
        assert_no_request(&peer).await;
    }
}

#[tokio::test]
async fn a_panicking_decision_propagates_from_a_spawned_exchange() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let request = effect(&peer.client());
    // Spawning also shows that the exchange future is Send.
    let exchange = tokio::spawn(async move {
        request
            .send_decided(
                after(Duration::from_secs(2)),
                limit(1024),
                async |_| -> Verdict<(), ()> { panic!("the decision failed") },
            )
            .await
    });
    let failure = exchange.await.expect_err("the decision panic was absorbed");
    assert!(failure.is_panic(), "{failure:?}");
    assert_no_request(&peer).await;
}
