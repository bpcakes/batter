//! Decided partial-response body failure integration tests.
#![cfg(feature = "operation")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_core::operation::OperationOwner;
use batter_outbound_http::{
    DecidedExchange, Handed, IncompleteBody, PreparedRequest, Verdict,
    http::{Method, StatusCode},
};
use peer::{Peer, Step, assert_within_reserve, limit, millis, write};
use std::time::Duration;
use tokio::time::Instant;

fn effect(peer: &Peer) -> PreparedRequest {
    peer.client()
        .request(Method::POST, ["v1", "effects"])
        .json(&serde_json::json!({ "effect": "example" }))
        .prepare()
        .expect("a valid request")
}

#[tokio::test]
async fn decided_truncated_body_retains_grant_head_and_transport_reason() {
    let peer = Peer::start([
        Step::Read,
        write("HTTP/1.1 202 Accepted\r\nx-receipt: secret-ref\r\ncontent-length: 10\r\n\r\npart"),
    ])
    .await;
    let operation = OperationOwner::new(Duration::from_secs(5)).unwrap();
    let outcome = effect(&peer)
        .send_decided_in(operation.context(), limit(1024), async |_| {
            Verdict::<_, ()>::Allow("grant-transport")
        })
        .await;
    assert_eq!(outcome.label(), "handed.partial_response.transport");
    assert!(!outcome.proves_unsent());
    let DecidedExchange::Handed(grant, Handed::PartialResponse(partial)) = outcome else {
        panic!("expected handed partial response: {outcome:?}");
    };
    assert_eq!(grant, "grant-transport");
    let (status, headers, failure) = partial.into_parts();
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(headers["x-receipt"], "secret-ref");
    assert!(headers.values().all(|value| value.is_sensitive()));
    assert_eq!(failure, IncompleteBody::Transport);
    peer.single_request().await;
}

#[tokio::test]
async fn decided_stalled_body_stops_at_deadline_and_retains_grant() {
    let peer = Peer::start([
        Step::Read,
        write("HTTP/1.1 200 OK\r\nx-receipt: deadline-ref\r\ncontent-length: 10\r\n\r\npart"),
        Step::Hold,
    ])
    .await;
    let operation = OperationOwner::new(millis(600)).unwrap();
    let outcome = effect(&peer)
        .send_decided_in(operation.context(), limit(1024), async |_| {
            Verdict::<_, ()>::Allow("grant-deadline")
        })
        .await;
    assert_within_reserve(operation.context().deadline(), Instant::now());
    assert_eq!(outcome.label(), "handed.partial_response.deadline");
    assert!(!outcome.proves_unsent());
    let DecidedExchange::Handed(grant, Handed::PartialResponse(partial)) = outcome else {
        panic!("expected handed partial response: {outcome:?}");
    };
    assert_eq!(grant, "grant-deadline");
    let (status, headers, failure) = partial.into_parts();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-receipt"], "deadline-ref");
    assert!(headers.values().all(|value| value.is_sensitive()));
    assert_eq!(failure, IncompleteBody::Deadline);
    peer.single_request().await;
}

#[tokio::test]
async fn decided_parent_cancellation_during_body_retains_grant_and_head() {
    let peer = Peer::start([
        Step::Read,
        write("HTTP/1.1 201 Created\r\nx-receipt: cancel-ref\r\ncontent-length: 10\r\n\r\npart"),
        Step::Hold,
    ])
    .await;
    let operation = OperationOwner::new(Duration::from_secs(5)).unwrap();
    let (outcome, ()) = tokio::join!(
        effect(&peer).send_decided_in(operation.context(), limit(1024), async |_| {
            Verdict::<_, ()>::Allow("grant-cancelled")
        }),
        async {
            peer.wait_writes(1).await;
            tokio::time::sleep(millis(200)).await;
            operation.cancel();
        },
    );
    assert_eq!(outcome.label(), "handed.partial_response.cancelled");
    assert!(!outcome.proves_unsent());
    let DecidedExchange::Handed(grant, Handed::PartialResponse(partial)) = outcome else {
        panic!("expected handed partial response: {outcome:?}");
    };
    assert_eq!(grant, "grant-cancelled");
    let (status, headers, failure) = partial.into_parts();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers["x-receipt"], "cancel-ref");
    assert!(headers.values().all(|value| value.is_sensitive()));
    assert_eq!(failure, IncompleteBody::Cancelled);
    peer.single_request().await;
}
