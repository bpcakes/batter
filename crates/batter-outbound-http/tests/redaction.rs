//! Request, response and refused-input values never reach Debug or Display.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "support/peer.rs"]
mod peer;

use batter_outbound_http::{
    Client, DecidedExchange, Exchange, Handed, Origin, PrepareError, RequestDraft, Verdict,
    http::{HeaderName, HeaderValue, Method, header},
};
use peer::{Peer, RefusingPort, Step, after, connect_timeout, limit, millis, write};
use serde::ser::{Error as _, Serialize, Serializer};
use std::{fmt::Debug, time::Duration};

const HOST: &str = "host-marker-61";
const SEGMENT: &str = "segment-marker-72";
const QUERY: &str = "query-marker-83";
const HEADER: &str = "header-marker-94";
const BODY: &str = "body-marker-a5";
const RESPONSE: &str = "response-marker-b6";
const GRANT: &str = "grant-marker-c7";
const REFUSAL: &str = "refusal-marker-d8";
const MARKERS: [&str; 8] = [HOST, SEGMENT, QUERY, HEADER, BODY, RESPONSE, GRANT, REFUSAL];

fn assert_hidden(rendered: &str) {
    for marker in MARKERS {
        assert!(!rendered.contains(marker), "{marker} leaked: {rendered}");
    }
}

fn assert_debug_hidden(value: &impl Debug) {
    assert_hidden(&format!("{value:?}"));
    assert_hidden(&format!("{value:#?}"));
}

fn assert_error_hidden(error: &impl std::error::Error) {
    assert_hidden(&error.to_string());
    assert_debug_hidden(error);
}

fn marked(client: &Client) -> RequestDraft {
    client
        .request(Method::POST, ["v1", SEGMENT])
        .query("reference", QUERY)
        .header(header::AUTHORIZATION, HeaderValue::from_static(HEADER))
        .body(HeaderValue::from_static("text/plain"), BODY)
}

struct Unserializable;

impl Serialize for Unserializable {
    fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(S::Error::custom(BODY))
    }
}

#[test]
fn client_origin_draft_and_prepared_request_show_no_values() {
    let origin = Origin::https(&format!("https://{HOST}.provider.example")).unwrap();
    assert_eq!(format!("{origin:?}"), "Origin(https)");
    let loopback = Origin::loopback("127.0.0.1:8080".parse().unwrap()).unwrap();
    assert_eq!(format!("{loopback:?}"), "Origin(loopback http)");
    let client = Client::new(origin, connect_timeout(Duration::from_secs(5))).unwrap();
    assert_eq!(format!("{client:?}"), "Client { .. }");
    let draft = marked(&client);
    assert_eq!(format!("{draft:?}"), "RequestDraft { .. }");
    let prepared = draft.prepare().unwrap();
    assert_eq!(format!("{prepared:?}"), "PreparedRequest { .. }");
    assert_eq!(format!("{prepared:#?}"), "PreparedRequest { .. }");
}

#[test]
fn origin_errors_do_not_echo_the_refused_input() {
    for input in [
        format!("https://user:{HOST}@provider.example"),
        format!("https://{HOST}@provider.example"),
        format!("https://provider.example/{HOST}"),
        format!("https://provider.example/?{HOST}=1"),
        format!("https://provider.example/#{HOST}"),
        format!("http://{HOST}.example"),
        format!("https://{HOST}.example:0"),
        format!("https://{HOST}.example:port"),
        HOST.to_owned(),
    ] {
        let error = Origin::https(&input).expect_err(&input);
        assert_error_hidden(&error);
    }
}

#[test]
fn preparation_errors_do_not_echo_request_values() {
    let client = Client::new(
        Origin::https("https://provider.example").unwrap(),
        connect_timeout(Duration::from_secs(5)),
    )
    .unwrap();
    let refusals = [
        marked(&client).header(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_static(HEADER),
        ),
        marked(&client).body(HeaderValue::from_static("text/plain"), BODY),
        client
            .request(Method::POST, [SEGMENT])
            .json(&Unserializable),
        client.request(Method::GET, [SEGMENT, ".."]),
        client.request(Method::GET, [SEGMENT, ""]),
        client
            .request(Method::CONNECT, [SEGMENT])
            .query("reference", QUERY),
    ];
    let mut seen = Vec::new();
    for draft in refusals {
        let error = draft.prepare().expect_err("refused");
        assert_error_hidden(&error);
        seen.push(error);
    }
    assert_eq!(
        seen,
        [
            PrepareError::ReservedHeader,
            PrepareError::BodyAlreadySet,
            PrepareError::Json,
            PrepareError::DotSegment,
            PrepareError::EmptySegment,
            PrepareError::ConnectMethod,
        ]
    );
}

#[tokio::test]
async fn outcomes_without_a_head_show_no_request_values() {
    let silent = Peer::start([Step::Read, Step::Hold]).await;
    let expired = marked(&silent.client()).prepare().unwrap();
    let not_started =
        batter_outbound_http::low_level::send(expired, after(Duration::ZERO), limit(64)).await;
    assert_eq!(not_started.label(), "not_started.deadline");
    assert_debug_hidden(&not_started);

    let refusing = RefusingPort::bind().await;
    let not_dispatched = batter_outbound_http::low_level::send(
        marked(&refusing.client()).prepare().unwrap(),
        after(Duration::from_secs(2)),
        limit(64),
    )
    .await;
    assert_eq!(not_dispatched.label(), "not_dispatched.connect_failed");
    assert_debug_hidden(&not_dispatched);

    let deadline = batter_outbound_http::low_level::send(
        marked(&silent.client()).prepare().unwrap(),
        after(millis(400)),
        limit(64),
    )
    .await;
    assert_eq!(deadline.label(), "unknown.deadline");
    assert_debug_hidden(&deadline);
    assert_request_carried_markers(&silent).await;

    let closing = Peer::start([Step::Read]).await;
    let transport = batter_outbound_http::low_level::send(
        marked(&closing.client()).prepare().unwrap(),
        after(Duration::from_secs(2)),
        limit(64),
    )
    .await;
    assert_eq!(transport.label(), "unknown.transport");
    assert_debug_hidden(&transport);
    assert_request_carried_markers(&closing).await;
}

#[tokio::test]
async fn decided_outcomes_show_no_application_request_or_received_values() {
    let length = RESPONSE.len();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nx-echo: {RESPONSE}\r\ncontent-length: {length}\r\n\r\n{RESPONSE}"
    );
    let peer = Peer::start([Step::Read, write(reply)]).await;
    let handed = batter_outbound_http::low_level::send_decided(
        marked(&peer.client()).prepare().unwrap(),
        after(Duration::from_secs(2)),
        limit(64),
        async |_| Verdict::<_, &str>::Allow(GRANT),
    )
    .await;
    assert_eq!(handed.label(), "handed.responded");
    assert_debug_hidden(&handed);
    let DecidedExchange::Handed(grant, Handed::Responded(response)) = &handed else {
        panic!("{handed:?}");
    };
    assert_eq!(*grant, GRANT);
    assert_eq!(response.body(), RESPONSE);
    assert_request_carried_markers(&peer).await;

    let silent = Peer::start([Step::Read, Step::Hold]).await;
    let refused = batter_outbound_http::low_level::send_decided(
        marked(&silent.client()).prepare().unwrap(),
        after(Duration::from_secs(2)),
        limit(64),
        async |_| Verdict::<&str, _>::Refuse(REFUSAL),
    )
    .await;
    assert!(matches!(refused, DecidedExchange::Refused(REFUSAL, _)));
    assert_debug_hidden(&refused);
    assert_debug_hidden(&Verdict::<&str, &str>::Allow(GRANT));
}

async fn assert_request_carried_markers(peer: &Peer) {
    let request = peer.single_request().await;
    for marker in [SEGMENT, QUERY, HEADER, BODY] {
        assert!(
            request.contains(marker),
            "{marker} was not sent: {request:?}"
        );
    }
}

#[tokio::test]
async fn responded_outcomes_show_no_received_values() {
    let length = RESPONSE.len();
    let head = format!(
        "HTTP/1.1 200 OK\r\nx-echo: {RESPONSE}\r\nset-cookie: s={RESPONSE}\r\n\
         content-length: {length}\r\n\r\n"
    );
    let whole = format!("{head}{RESPONSE}");
    let short = format!("{head}{}", &RESPONSE[..length / 2]);
    let cases = [
        (whole.clone(), length, "responded"),
        (whole, length - 1, "partial_response.too_large"),
        (short, length, "partial_response.transport"),
    ];
    for (script, bytes, label) in cases {
        let peer = Peer::start([Step::Read, write(script)]).await;
        let outcome = batter_outbound_http::low_level::send(
            marked(&peer.client()).prepare().unwrap(),
            after(Duration::from_secs(2)),
            limit(bytes),
        )
        .await;
        assert_eq!(outcome.label(), label);
        assert_debug_hidden(&outcome);
        match outcome {
            Exchange::Responded(response) => {
                assert_debug_hidden(&response);
                assert_debug_hidden(response.body());
                assert_debug_hidden(response.headers());
                assert_eq!(
                    response.headers()[HeaderName::from_static("x-echo")],
                    RESPONSE
                );
                assert_eq!(response.body(), RESPONSE);
                let parts = response.into_parts();
                assert_debug_hidden(&parts);
                assert_debug_hidden(&parts.2);
                assert_eq!(parts.2, RESPONSE);
            }
            Exchange::PartialResponse(partial) => {
                assert_debug_hidden(&partial);
                assert_debug_hidden(partial.headers());
                assert_eq!(
                    partial.headers()[HeaderName::from_static("x-echo")],
                    RESPONSE
                );
                let parts = partial.into_parts();
                assert_debug_hidden(&parts);
            }
            other => panic!("{other:?}"),
        }
        assert_request_carried_markers(&peer).await;
    }
}
