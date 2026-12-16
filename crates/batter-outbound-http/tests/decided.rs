//! `send_decided`: the application's decision is asked inside the exchange,
//! after connection setup and before handoff.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_outbound_http::{
    Client, ConnectFailure, DecidedExchange, Handed, IncompleteBody, MINIMUM_ATTEMPT, NotAsked,
    PreparedRequest, RESERVE, StartRefusal, UnknownReason, UnsentReason, Verdict,
    http::{Method, StatusCode},
};
use peer::{
    Peer, RefusingPort, Step, after, assert_client_hello_only, assert_no_request_markers, limit,
    millis, write,
};
use std::{
    future::{pending, poll_fn},
    pin::pin,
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

fn recorded(
    invoked: &AtomicBool,
) -> impl AsyncFnOnce(Instant) -> Verdict<&'static str, &'static str> + '_ {
    move |_| {
        invoked.store(true, Ordering::SeqCst);
        async { Verdict::Allow("grant") }
    }
}

async fn assert_no_request(peer: &Peer) {
    peer.wait_closed(1).await;
    assert_eq!(peer.connections(), 1);
    assert!(peer.requests().is_empty(), "{:?}", peer.requests());
    assert!(peer.partial().is_empty(), "partial: {:?}", peer.partial());
    assert_eq!(peer.received(), 0, "request bytes reached the peer");
}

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
        let outcome = batter_outbound_http::low_level::send_decided(
            effect(&peer.client()),
            deadline,
            limit(1024),
            recorded(&invoked),
        )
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
    let outcome = batter_outbound_http::low_level::send_decided(
        effect(&refusing.client()),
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
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let invoked = AtomicBool::new(false);
    let outcome = batter_outbound_http::low_level::send_decided(
        effect(&peer.tls_client(millis(300))),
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
    peer.wait_closed(1).await;
    assert_client_hello_only(&peer.stream(0));
    assert_no_request_markers(&peer.stream(0), "/v1/effects");
    // The exchange deadline ends it while the connect timeout is longer. The
    // request is prepared first: building an HTTPS client can read the host's
    // trust store, which must not spend the short deadline.
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let request = effect(&peer.tls_client(Duration::from_secs(10)));
    let deadline = after(millis(600));
    let outcome = batter_outbound_http::low_level::send_decided(
        request,
        deadline,
        limit(1024),
        recorded(&invoked),
    )
    .await;
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert!(
        !invoked.load(Ordering::SeqCst),
        "asked before TLS completed"
    );
    peer.wait_closed(1).await;
    assert_client_hello_only(&peer.stream(0));
    assert_no_request_markers(&peer.stream(0), "/v1/effects");
}

#[tokio::test(start_paused = true)]
async fn a_setup_starved_of_budget_still_ends_at_the_exchange_deadline() {
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let invoked = AtomicBool::new(false);
    let request = effect(&peer.tls_client(Duration::from_secs(10)));
    let deadline = after(millis(600));
    let exchange = batter_outbound_http::low_level::send_decided(
        request,
        deadline,
        limit(1024),
        recorded(&invoked),
    );
    let mut exchange = pin!(exchange);
    let mut poll_starved = |cx: &mut std::task::Context<'_>| {
        while let Poll::Ready(unit) = coop::poll_proceed(cx) {
            unit.made_progress();
        }
        Poll::Ready(exchange.as_mut().poll(cx))
    };
    let first = poll_fn(&mut poll_starved).await;
    assert!(
        first.is_pending(),
        "the exchange ended before its setup wait"
    );
    tokio::time::advance(deadline - RESERVE - Instant::now()).await;
    let Poll::Ready(outcome) = poll_fn(poll_starved).await else {
        panic!("a setup starved of budget outlived its deadline");
    };
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert!(!invoked.load(Ordering::SeqCst), "asked during setup");
}

#[tokio::test]
async fn the_decision_runs_on_the_established_connection_and_an_allowed_request_is_sent_once() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer.client());
    let deadline = after(Duration::from_secs(2));
    let outcome = batter_outbound_http::low_level::send_decided(
        request,
        deadline,
        limit(1024),
        async |exchange_deadline| {
            peer.wait_connections(1).await;
            tokio::time::sleep(millis(50)).await;
            Verdict::<_, ()>::Allow((exchange_deadline, peer.received()))
        },
    )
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
    assert_eq!(response.body(), "origin");
    let request = peer.single_request().await;
    assert_eq!(request.request_line(), "POST /v1/effects HTTP/1.1");
    assert_eq!(request.body(), br#"{"effect":"example"}"#);
}

#[tokio::test]
async fn an_allowed_request_keeps_the_callers_response_limit() {
    let peer = Peer::start([Step::Read, write(OK)]).await;
    let request = effect(&peer.client());
    let outcome = batter_outbound_http::low_level::send_decided(
        request,
        after(Duration::from_secs(2)),
        limit(4),
        async |_| Verdict::<_, ()>::Allow("grant"),
    )
    .await;
    assert_eq!(
        outcome.label(),
        "handed.partial_response.too_large",
        "{outcome:?}"
    );
    assert!(!outcome.proves_unsent());
    let DecidedExchange::Handed("grant", Handed::PartialResponse(response)) = &outcome else {
        unreachable!("checked by the label");
    };
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.failure(), IncompleteBody::TooLarge);
    let request = peer.single_request().await;
    assert_eq!(request.request_line(), "POST /v1/effects HTTP/1.1");
}

#[tokio::test]
async fn a_refusal_sends_no_request() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let outcome = batter_outbound_http::low_level::send_decided(
        effect(&peer.client()),
        after(Duration::from_secs(2)),
        limit(1024),
        async |_| Verdict::<(), _>::Refuse("revoked"),
    )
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
    let outcome =
        batter_outbound_http::low_level::send_decided(request, deadline, limit(1024), async |_| {
            Verdict::<_, ()>::Allow("grant")
        })
        .await;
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
    let outcome = batter_outbound_http::low_level::send_decided(
        request,
        deadline,
        limit(1024),
        async move |_| {
            let _alive = Alive(decision);
            pending::<Verdict<(), ()>>().await
        },
    )
    .await;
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

struct Alive(Arc<AtomicBool>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug)]
enum Ending {
    Close,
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

#[tokio::test]
async fn a_peer_end_racing_the_verdict_never_claims_unsent_for_a_written_request() {
    for ending in [Ending::Close, Ending::Unsolicited] {
        for _ in 0..20 {
            let peer = Peer::start(ending.script()).await;
            let outcome = batter_outbound_http::low_level::send_decided(
                effect(&peer.client()),
                after(Duration::from_secs(2)),
                limit(1024),
                async |_| {
                    peer.wait_writes(1).await;
                    Verdict::<_, ()>::Allow("grant")
                },
            )
            .await;
            if outcome.proves_unsent() {
                assert!(
                    matches!(&outcome, DecidedExchange::AllowedUnsent("grant", unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                    "{ending:?}: {outcome:?}"
                );
                assert_no_request(&peer).await;
            } else {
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
    let exchange = tokio::spawn(async move {
        batter_outbound_http::low_level::send_decided(
            request,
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
