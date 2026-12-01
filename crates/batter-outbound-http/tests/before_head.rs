//! Outcomes before a response head: refusals, connect failures and unknowns.
//!
//! Every request goes to a loopback fault peer that counts connections and
//! complete requests, so each outcome is checked against what reached it.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_outbound_http::{
    Client, ConnectFailure, Exchange, MINIMUM_ATTEMPT, PreparedRequest, RESERVE, StartRefusal,
    UnknownReason, http::Method,
};
use peer::{
    Peer, RefusingPort, Step, after, assert_client_hello_only, assert_client_hello_then_alerts,
    assert_no_request_markers, assert_within_reserve, limit, millis, write,
};
use std::time::Duration;
use tokio::time::Instant;

fn effect(client: &Client) -> PreparedRequest {
    client
        .request(Method::POST, ["v1", "effects"])
        .json(&serde_json::json!({ "effect": "example" }))
        .prepare()
        .expect("a valid request")
}

async fn send(prepared: PreparedRequest, deadline: Instant) -> Exchange {
    prepared.send(deadline, limit(1024)).await
}

#[tokio::test]
async fn passed_deadline_does_not_start() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let passed = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("an earlier instant");
    let outcome = send(effect(&peer.client()), passed).await;
    assert!(
        matches!(&outcome, Exchange::NotStarted(refusal) if refusal.reason() == StartRefusal::DeadlineTooClose),
        "{outcome:?}"
    );
    assert!(outcome.proves_unsent());
    assert_eq!(outcome.label(), "not_started.deadline");
    peer.assert_untouched().await;
}

#[tokio::test]
async fn deadline_inside_reserve_and_minimum_attempt_does_not_start() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let window = RESERVE + MINIMUM_ATTEMPT;
    for budget in [Duration::ZERO, RESERVE, window - millis(5)] {
        let outcome = send(effect(&peer.client()), after(budget)).await;
        assert!(
            matches!(&outcome, Exchange::NotStarted(refusal) if refusal.reason() == StartRefusal::DeadlineTooClose),
            "{budget:?}: {outcome:?}"
        );
        assert!(outcome.proves_unsent());
    }
    peer.assert_untouched().await;
}

#[tokio::test]
async fn deadline_beyond_the_refusal_window_starts_one_request() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let prepared = effect(&peer.client());
    let outcome = send(prepared, after(RESERVE + MINIMUM_ATTEMPT + millis(250))).await;
    assert!(
        matches!(outcome, Exchange::Unknown(UnknownReason::Deadline)),
        "{outcome:?}"
    );
    assert_eq!(
        peer.single_request().await.request_line(),
        "POST /v1/effects HTTP/1.1"
    );
}

#[tokio::test]
async fn refused_connection_is_not_dispatched() {
    let mut refusing = RefusingPort::bind().await;
    let outcome = send(effect(&refusing.client()), after(Duration::from_secs(2))).await;
    assert!(
        matches!(&outcome, Exchange::NotDispatched(failure) if failure.failure() == ConnectFailure::Failed),
        "{outcome:?}"
    );
    assert!(outcome.proves_unsent());
    assert_eq!(outcome.label(), "not_dispatched.connect_failed");
    refusing.assert_reserved().await;
}

/// The peer answers the ClientHello with HTTP and then keeps reading until the
/// client closes, so the whole stream is checked: one ClientHello, then at most
/// the TLS alerts a failed handshake may send, and no request marker anywhere.
#[tokio::test]
async fn failed_tls_handshake_is_not_dispatched_and_sends_no_http() {
    let peer = Peer::start([
        Step::Sniff,
        write("HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n"),
        Step::Hold,
    ])
    .await;
    let client = peer.tls_client(Duration::from_secs(2));
    let outcome = send(effect(&client), after(Duration::from_secs(2))).await;
    assert!(
        matches!(&outcome, Exchange::NotDispatched(failure) if failure.failure() == ConnectFailure::Failed),
        "{outcome:?}"
    );
    assert!(outcome.proves_unsent());
    peer.wait_closed(1).await;
    assert_eq!(peer.connections(), 1);
    let stream = peer.stream(0);
    assert_client_hello_then_alerts(&stream);
    assert_no_request_markers(&stream, TARGET);
}

/// The request target every TLS check here looks for, beside `HTTP/1.1`.
const TARGET: &str = "/v1/effects";

/// A ClientHello record of `body`, framed correctly.
fn hello_carrying(body: &[u8]) -> Vec<u8> {
    let length = u8::try_from(body.len()).expect("a short body");
    let message = [&[1, 0, 0, length][..], body].concat();
    let record_length = u8::try_from(message.len()).expect("a short record");
    [&[22, 3, 1, 0, record_length][..], &message].concat()
}

/// The marker check rejects a well-framed hello that carries the request
/// target or an HTTP version, which both framing checks accept, and accepts an
/// ordinary hello.
#[test]
fn the_marker_check_rejects_a_request_inside_a_well_framed_hello() {
    let ordinary = hello_carrying(&[0xaa, 0xbb]);
    assert_no_request_markers(&ordinary, TARGET);
    for marker in [&b"POST /v1/effects"[..], b"HTTP/1.1"] {
        let carrying = hello_carrying(marker);
        assert_client_hello_only(&carrying);
        assert_client_hello_then_alerts(&carrying);
        let checked = std::panic::catch_unwind(|| assert_no_request_markers(&carrying, TARGET));
        assert!(checked.is_err(), "accepted {carrying:?}");
    }
}

/// A ClientHello message split across two handshake records at `cut` bytes
/// into the message.
fn hello_split_at(body: &[u8], cut: usize) -> Vec<u8> {
    let length = u8::try_from(body.len()).expect("a short body");
    let message = [&[1, 0, 0, length][..], body].concat();
    let (head, tail) = message.split_at(cut);
    let record = |payload: &[u8]| {
        let length = u8::try_from(payload.len()).expect("a short record");
        [&[22, 3, 1, 0, length][..], payload].concat()
    };
    [record(head), record(tail)].concat()
}

/// The marker check also searches the handshake payload as the peer
/// reassembles it: a marker split across two handshake records, which the raw
/// stream interrupts with a record header, is still rejected.
#[test]
fn the_marker_check_rejects_a_marker_split_across_handshake_records() {
    let marker = b"POST /v1/effects";
    // The four-byte message header, then "POST /v1" in the first record.
    let split = hello_split_at(marker, 4 + 8);
    assert_client_hello_only(&split);
    assert!(
        !String::from_utf8_lossy(&split).contains(TARGET),
        "the raw stream holds the marker whole, so this is no split"
    );
    let checked = std::panic::catch_unwind(|| assert_no_request_markers(&split, TARGET));
    assert!(checked.is_err(), "accepted a marker split across records");
}

/// The failed-handshake check accepts one ClientHello, whole or split across
/// records, followed by nothing or by whole alerts, and rejects a request
/// fragment after the hello or after an alert, another record type, an alert
/// before the hello, a malformed alert and a cut alert.
#[test]
fn the_failed_handshake_check_allows_only_alerts_after_the_hello() {
    let whole = [22, 3, 1, 0, 6, 1, 0, 0, 2, 0xaa, 0xbb];
    let split = [22, 3, 1, 0, 5, 1, 0, 0, 2, 0xaa, 22, 3, 1, 0, 1, 0xbb];
    let alert = [21, 3, 3, 0, 2, 2, 50];
    for accepted in [
        whole.to_vec(),
        [&whole[..], &alert].concat(),
        [&split[..], &alert, &alert].concat(),
    ] {
        assert_client_hello_then_alerts(&accepted);
    }
    for rejected in [
        [&whole[..], b"POST "].concat(),
        [&whole[..], &alert, b"POST "].concat(),
        [&whole[..], &[23, 3, 3, 0, 1, 0]].concat(),
        [&alert[..], &whole].concat(),
        [&whole[..], &[21, 3, 3, 0, 3, 2, 50, 0]].concat(),
        [&whole[..], &[21, 3, 3, 0, 2, 0, 50]].concat(),
        [&whole[..], &alert[..alert.len() - 1]].concat(),
    ] {
        let checked = std::panic::catch_unwind(|| assert_client_hello_then_alerts(&rejected));
        assert!(checked.is_err(), "accepted {rejected:?}");
    }
}

#[tokio::test]
async fn stalled_tls_handshake_times_out_as_not_dispatched() {
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let connect = millis(300);
    let prepared = effect(&peer.tls_client(connect));
    let started = Instant::now();
    let deadline = after(Duration::from_secs(3));
    let outcome = send(prepared, deadline).await;
    let returned = Instant::now();
    assert!(
        matches!(&outcome, Exchange::NotDispatched(failure) if failure.failure() == ConnectFailure::TimedOut),
        "{outcome:?}"
    );
    assert!(outcome.proves_unsent());
    assert_eq!(outcome.label(), "not_dispatched.connect_timeout");
    assert!(returned - started >= connect);
    assert!(returned < deadline - RESERVE);
    assert_only_a_client_hello(&peer).await;
}

#[tokio::test]
async fn deadline_expiring_while_connecting_is_not_started() {
    let peer = Peer::start([Step::Sniff, Step::Hold]).await;
    let prepared = effect(&peer.tls_client(Duration::from_secs(10)));
    let deadline = after(millis(600));
    let outcome = send(prepared, deadline).await;
    assert_within_reserve(deadline, Instant::now());
    assert!(
        matches!(&outcome, Exchange::NotStarted(refusal) if refusal.reason() == StartRefusal::DeadlineTooClose),
        "{outcome:?}"
    );
    assert!(outcome.proves_unsent());
    assert_only_a_client_hello(&peer).await;
}

/// A stalled handshake's connection carried exactly one ClientHello in whole
/// records and nothing after it, read through to the end of the stream, with
/// no request marker anywhere in it.
async fn assert_only_a_client_hello(peer: &Peer) {
    peer.wait_closed(1).await;
    assert_eq!(peer.connections(), 1);
    let stream = peer.stream(0);
    assert_client_hello_only(&stream);
    assert_no_request_markers(&stream, TARGET);
}

#[tokio::test]
async fn close_before_reading_is_unknown_on_one_connection() {
    let peer = Peer::start([]).await;
    let outcome = send(effect(&peer.client()), after(Duration::from_secs(2))).await;
    assert!(
        matches!(outcome, Exchange::Unknown(UnknownReason::Transport)),
        "{outcome:?}"
    );
    assert!(!outcome.proves_unsent());
    assert_eq!(outcome.label(), "unknown.transport");
    assert_eq!(peer.connections(), 1, "the request was replayed");
}

#[tokio::test]
async fn close_after_the_full_request_is_unknown() {
    let peer = Peer::start([Step::Read]).await;
    let outcome = send(effect(&peer.client()), after(Duration::from_secs(2))).await;
    assert!(
        matches!(outcome, Exchange::Unknown(UnknownReason::Transport)),
        "{outcome:?}"
    );
    assert!(!outcome.proves_unsent());
    assert_eq!(
        peer.single_request().await.body(),
        br#"{"effect":"example"}"#
    );
}

#[tokio::test]
async fn reset_after_the_full_request_is_unknown() {
    let peer = Peer::start([Step::Read, Step::Reset]).await;
    let outcome = send(effect(&peer.client()), after(Duration::from_secs(2))).await;
    assert!(
        matches!(outcome, Exchange::Unknown(UnknownReason::Transport)),
        "{outcome:?}"
    );
    assert_eq!(
        peer.single_request().await.body(),
        br#"{"effect":"example"}"#
    );
}

#[tokio::test]
async fn malformed_or_truncated_head_is_unknown() {
    for head in [
        &b"NOT-HTTP 200\r\n\r\n"[..],
        b"HTTP/1.1 200 OK\r\ncontent-len",
    ] {
        let peer = Peer::start([Step::Read, write(head)]).await;
        let outcome = send(effect(&peer.client()), after(Duration::from_secs(2))).await;
        assert!(
            matches!(outcome, Exchange::Unknown(UnknownReason::Transport)),
            "{outcome:?}"
        );
        peer.single_request().await;
    }
}

#[tokio::test]
async fn silent_peer_is_unknown_within_the_reserve() {
    let peer = Peer::start([Step::Read, Step::Hold]).await;
    let prepared = effect(&peer.client());
    let deadline = after(millis(600));
    let outcome = send(prepared, deadline).await;
    assert_within_reserve(deadline, Instant::now());
    assert!(
        matches!(outcome, Exchange::Unknown(UnknownReason::Deadline)),
        "{outcome:?}"
    );
    assert!(!outcome.proves_unsent());
    assert_eq!(outcome.label(), "unknown.deadline");
    peer.single_request().await;
}
