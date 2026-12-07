//! Metrics follow the same outer response-construction boundary as observations.
#![cfg(feature = "metrics")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "metrics/capture.rs"]
mod capture;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    middleware,
    routing::{any, get},
};
use batter_axum::{
    GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget, low_level::observe_http,
};
use batter_core::{
    lifecycle::ShutdownHandle,
    telemetry::metrics::{catalog::http::*, facade},
};
use capture::Capture;
use std::{
    future::{Future, pending},
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};
use tower::ServiceExt;

fn request(path: &str) -> Request<Body> {
    Request::builder().uri(path).body(Body::empty()).unwrap()
}
fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}
fn total(capture: &Capture, name: &str, labels: &[(&str, &str)]) -> f64 {
    capture.values(name, labels).iter().sum()
}

#[tokio::test]
async fn protected_http_counts_status_classes_routes_methods_and_single_outer_ownership() {
    let capture = Capture::default();
    let _recorder = facade::set_default_local_recorder(&capture);
    let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let policy = RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(Duration::from_secs(1)).unwrap(),
    );
    let routes = GuardedRouter::new()
        .route(
            "/metrics/items/{id}",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .route("/metrics/denied", get(|| async { StatusCode::FORBIDDEN }))
        .route("/metrics/method", any(|| async { StatusCode::NO_CONTENT }))
        .layer(middleware::from_fn(observe_http));
    let client = HttpBoundary::new(policy)
        .assemble(routes)
        .await
        .unwrap()
        .in_process();
    for id in ["secret-one", "secret-two"] {
        assert_eq!(
            client
                .request(request(&format!("/metrics/items/{id}?token=secret")))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
    assert_eq!(
        client.request(request("/metrics/denied")).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client.request(request("/unknown-secret")).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .request(
                Request::builder()
                    .uri("/metrics/method")
                    .method("SECRET-METHOD")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        total(
            &capture,
            HTTP_RESPONSE_CONSTRUCTIONS,
            &[("route", "/metrics/items/{id}"), ("result", "5xx")]
        ),
        2.0
    );
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS, &[("result", "4xx")]),
        2.0
    );
    assert_eq!(total(&capture, HTTP_RESPONSE_CONSTRUCTIONS, &[]), 5.0);
    assert_eq!(
        capture
            .values(HTTP_RESPONSE_CONSTRUCTION_DURATION, &[("method", "OTHER")])
            .len(),
        1
    );
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE, &[]),
        0.0
    );
    assert!(
        capture
            .keys()
            .iter()
            .flat_map(|key| key.labels())
            .all(|label| !label.value().contains("secret") && !label.value().contains("SECRET"))
    );
}

#[tokio::test(start_paused = true)]
async fn pending_cancelled_and_panicking_boundaries_balance_active_work_once() {
    let capture = Capture::default();
    let _recorder = facade::set_default_local_recorder(&capture);
    let router = Router::new()
        .route("/metrics/pending", get(pending::<StatusCode>))
        .layer(middleware::from_fn(observe_http))
        .layer(middleware::from_fn(observe_http));
    let unpolled = router.clone().oneshot(request("/metrics/pending"));
    drop(unpolled);
    assert!(capture.keys().is_empty());
    let mut first = Box::pin(router.clone().oneshot(request("/metrics/pending")));
    let mut second = Box::pin(router.oneshot(request("/metrics/pending")));
    assert!(poll_once(first.as_mut()).is_pending());
    assert!(poll_once(second.as_mut()).is_pending());
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE, &[]),
        2.0
    );
    tokio::time::advance(Duration::from_millis(40)).await;
    drop(first);
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE, &[]),
        1.0
    );
    drop(second);
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE, &[]),
        0.0
    );
    assert_eq!(
        total(
            &capture,
            HTTP_RESPONSE_CONSTRUCTIONS,
            &[("result", "dropped")]
        ),
        2.0
    );
    assert_eq!(
        capture.values(HTTP_RESPONSE_CONSTRUCTION_DURATION, &[]),
        vec![0.04, 0.04]
    );
    let router = Router::new()
        .route(
            "/metrics/panic",
            get(|| async {
                panic!("fixture panic");
                #[allow(
                    unreachable_code,
                    reason = "the handler deliberately panics before its declared result"
                )]
                StatusCode::OK
            }),
        )
        .layer(middleware::from_fn(observe_http));
    let mut call = Box::pin(router.oneshot(request("/metrics/panic")));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| poll_once(call.as_mut())))
            .is_err()
    );
    drop(call);
    assert_eq!(
        total(
            &capture,
            HTTP_RESPONSE_CONSTRUCTIONS,
            &[("result", "panicked")]
        ),
        1.0
    );
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE, &[]),
        0.0
    );
}

struct StreamingBody;
impl http_body::Body for StreamingBody {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Poll::Pending
    }
}

#[tokio::test]
async fn returned_stream_is_outside_response_construction_metrics() {
    let capture = Capture::default();
    let _recorder = facade::set_default_local_recorder(&capture);
    let router = Router::new()
        .route(
            "/metrics/stream",
            get(|| async { Body::new(StreamingBody) }),
        )
        .layer(middleware::from_fn(observe_http));
    let response = router.oneshot(request("/metrics/stream")).await.unwrap();
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS, &[("result", "2xx")]),
        1.0
    );
    assert_eq!(
        total(&capture, HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE, &[]),
        0.0
    );
    drop(response);
    assert_eq!(total(&capture, HTTP_RESPONSE_CONSTRUCTIONS, &[]), 1.0);
}
