//! `send_decided`: the application's decision is asked inside the exchange,
//! after connection setup and before handoff.
//!
//! Every request goes to a loopback fault peer that counts connections, the
//! bytes it reads, complete requests and closes, so each outcome is checked
//! against what reached it.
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
use peer::{
    Peer, RefusingPort, Step, after, assert_client_hello_only, assert_no_request_markers,
    assert_within_reserve, limit, millis, write,
};
use std::{
    future::{pending, poll_fn},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};
use tokio::{task::coop, time::Instant};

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

/// The exchange ended, the peer closed its side, and not one request byte
/// reached it: no byte read, so no complete request and no partial one.
async fn assert_no_request(peer: &Peer) {
    peer.wait_closed(1).await;
    assert_eq!(peer.connections(), 1);
    assert!(peer.requests().is_empty(), "{:?}", peer.requests());
    assert!(peer.partial().is_empty(), "partial: {:?}", peer.partial());
    assert_eq!(peer.received(), 0, "request bytes reached the peer");
}

/// The fixture behind `assert_no_request`: a request abandoned part-way is
/// recorded and its bytes are counted, so "no request" means no request byte
/// reached the peer.
#[tokio::test]
async fn the_peer_records_a_request_abandoned_part_way() {
    use tokio::io::AsyncWriteExt;
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let mut raw = tokio::net::TcpStream::connect(peer.address())
        .await
        .unwrap();
    let partial = b"POST /v1/effects HTTP/1.1\r\ncontent-length: 20\r\n\r\n{\"effect\":";
    raw.write_all(partial).await.unwrap();
    raw.shutdown().await.unwrap();
    drop(raw);
    peer.wait_closed(1).await;
    assert!(peer.requests().is_empty());
    assert_eq!(peer.partial(), [partial.to_vec()]);
    assert_eq!(peer.received(), partial.len());
}

/// The fixture behind the TLS setup checks accepts one ClientHello, whole or
/// split across records, and rejects a request after it, another record
/// type, a second handshake message and a cut record.
#[test]
fn the_client_hello_check_rejects_anything_but_one_hello() {
    let whole = [22, 3, 1, 0, 6, 1, 0, 0, 2, 0xaa, 0xbb];
    let split = [22, 3, 1, 0, 5, 1, 0, 0, 2, 0xaa, 22, 3, 1, 0, 1, 0xbb];
    assert_client_hello_only(&whole);
    assert_client_hello_only(&split);
    let request = [&whole[..], b"POST /v1/effects HTTP/1.1\r\n"].concat();
    let data = [&whole[..], &[23, 3, 3, 0, 1, 0]].concat();
    let second = [&whole[..], &[22, 3, 1, 0, 4, 2, 0, 0, 0]].concat();
    let cut = &whole[..whole.len() - 1];
    for bytes in [&request[..], &data, &second, cut] {
        let checked = std::panic::catch_unwind(|| assert_client_hello_only(bytes));
        assert!(checked.is_err(), "accepted {bytes:?}");
    }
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
    // The connection carried its ClientHello, nothing after it and no
    // request marker anywhere.
    peer.wait_closed(1).await;
    assert_client_hello_only(&peer.stream(0));
    assert_no_request_markers(&peer.stream(0), "/v1/effects");
    // The exchange deadline ends it while the connect timeout is longer. The
    // request is prepared first: building an HTTPS client can read the host's
    // trust store, which must not spend the short deadline.
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let request = effect(&peer.tls_client(Duration::from_secs(10)));
    let deadline = after(millis(600));
    let outcome = request
        .send_decided(deadline, limit(1024), recorded(&invoked))
        .await;
    assert_within_reserve(deadline, Instant::now());
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert!(
        !invoked.load(Ordering::SeqCst),
        "asked before TLS completed"
    );
    peer.wait_closed(1).await;
    assert_client_hello_only(&peer.stream(0));
    assert_no_request_markers(&peer.stream(0), "/v1/effects");
}

/// A task that never leaves the exchange cooperative budget still sees the
/// exchange deadline during a stalled TLS handshake, because the decided setup
/// wait reads its stops directly. Every poll of the exchange here comes after
/// the task's budget was spent.
#[tokio::test]
async fn a_setup_starved_of_budget_still_ends_at_the_exchange_deadline() {
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let invoked = AtomicBool::new(false);
    // Prepared first, so building the HTTPS client spends none of the
    // deadline and the exchange starts its setup.
    let request = effect(&peer.tls_client(Duration::from_secs(10)));
    let deadline = after(millis(600));
    let exchange = request.send_decided(deadline, limit(1024), recorded(&invoked));
    let mut exchange = pin!(exchange);
    let mut starved = poll_fn(|cx| {
        while let Poll::Ready(unit) = coop::poll_proceed(cx) {
            unit.made_progress();
        }
        exchange.as_mut().poll(cx)
    });
    // The first starved poll is still in setup, not refused at entry.
    let first = poll_fn(|cx| Poll::Ready(Pin::new(&mut starved).poll(cx))).await;
    assert!(
        first.is_pending(),
        "the exchange ended before its setup wait"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), starved)
        .await
        .expect("a setup starved of budget outlived its deadline");
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert!(!invoked.load(Ordering::SeqCst), "asked during setup");
}

#[tokio::test]
async fn the_decision_runs_on_the_established_connection_and_an_allowed_request_is_sent_once() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer.client());
    let deadline = after(Duration::from_secs(2));
    let outcome = request
        .send_decided(deadline, limit(1024), async |exchange_deadline| {
            // The connection already exists; not one request byte reaches
            // the peer while the decision runs.
            peer.wait_connections(1).await;
            tokio::time::sleep(millis(50)).await;
            Verdict::<_, ()>::Allow((exchange_deadline, peer.received()))
        })
        .await;
    assert_eq!(outcome.label(), "handed.responded", "{outcome:?}");
    assert!(!outcome.proves_unsent());
    let DecidedExchange::Handed((exchange_deadline, received), Handed::Responded(response)) =
        outcome
    else {
        unreachable!("checked by the label");
    };
    assert_eq!(exchange_deadline, deadline - RESERVE);
    assert_eq!(received, 0, "request bytes arrived while the decision ran");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.body().complete().unwrap(), "origin");
    let request = peer.single_request().await;
    assert_eq!(request.request_line(), "POST /v1/effects HTTP/1.1");
    assert_eq!(request.body(), br#"{"effect":"example"}"#);
}

/// The caller's response limit reaches the handed-off exchange: a body larger
/// than the limit is reported as too large, with the grant and the status.
#[tokio::test]
async fn an_allowed_request_keeps_the_callers_response_limit() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer.client());
    // The peer's body is six bytes.
    let outcome = request
        .send_decided(after(Duration::from_secs(2)), limit(4), async |_| {
            Verdict::<_, ()>::Allow("grant")
        })
        .await;
    assert_eq!(
        outcome.label(),
        "handed.responded.body_too_large",
        "{outcome:?}"
    );
    let DecidedExchange::Handed("grant", Handed::Responded(response)) = &outcome else {
        unreachable!("checked by the label");
    };
    assert_eq!(response.status(), StatusCode::OK);
    let request = peer.single_request().await;
    assert_eq!(request.request_line(), "POST /v1/effects HTTP/1.1");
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

/// How the peer ends a connection that carries no request yet. Either way it
/// keeps reading, so a request written afterwards would reach it.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// It ends its sending side (FIN).
    Close,
    /// It answers before any request.
    Unsolicited,
}

impl Ending {
    fn script(self) -> Vec<Step> {
        match self {
            Self::Close => vec![Step::Shutdown, Step::Read],
            Self::Unsolicited => vec![
                write("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"),
                Step::Read,
            ],
        }
    }
}

/// A verdict that follows the peer's end with no pause can go either way,
/// because the exchange sees only an end its own idle read has returned. In
/// every run, an outcome that claims unsent left no request byte at the peer,
/// and any other outcome is a handoff. The private
/// `transport/socket_decision_tests.rs` releases the verdict only after the
/// client's read returned the end, and shows that case unsent.
#[tokio::test]
async fn a_peer_end_racing_the_verdict_never_claims_unsent_for_a_written_request() {
    for ending in [Ending::Close, Ending::Unsolicited] {
        for _ in 0..20 {
            let peer = Peer::start(ending.script()).await;
            let outcome = effect(&peer.client())
                .send_decided(after(Duration::from_secs(2)), limit(1024), async |_| {
                    peer.wait_writes(1).await;
                    Verdict::<_, ()>::Allow("grant")
                })
                .await;
            if outcome.proves_unsent() {
                assert!(
                    matches!(&outcome, DecidedExchange::AllowedUnsent("grant", unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                    "{ending:?}: {outcome:?}"
                );
                assert_no_request(&peer).await;
            } else {
                // Handed off: `Unknown`, or `Responded` when the peer's early
                // answer is read as the response.
                assert!(
                    matches!(outcome, DecidedExchange::Handed("grant", _)),
                    "{ending:?}: {outcome:?}"
                );
            }
        }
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
