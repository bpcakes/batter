//! This executable owns the process-wide route table exclusively.
#![cfg(feature = "metrics")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[path = "metrics/capture.rs"]
mod capture;
use axum::{Router, body::Body, http::Request, middleware, routing::get};
use batter_axum::low_level::observe_http;
use batter_core::telemetry::metrics::{INVALID_NAME, OVERFLOW_NAME, catalog::http::*, facade};
use tower::ServiceExt;

#[tokio::test]
async fn template_storm_and_invalid_templates_keep_bounded_labels() {
    let capture = capture::Capture::default();
    let _recorder = facade::set_default_local_recorder(&capture);
    for index in 0..HTTP_ROUTE_CAPACITY * 3 {
        let path = format!("/generated/{index}");
        let router = Router::new()
            .route(&path, get(|| async {}))
            .layer(middleware::from_fn(observe_http));
        router
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
    }
    let long = format!("/{}", "x".repeat(HTTP_ROUTE_MAX_LEN));
    Router::new()
        .route(&long, get(|| async {}))
        .layer(middleware::from_fn(observe_http))
        .oneshot(Request::builder().uri(&long).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        capture
            .values(HTTP_RESPONSE_CONSTRUCTIONS, &[("route", OVERFLOW_NAME)])
            .iter()
            .sum::<f64>(),
        (HTTP_ROUTE_CAPACITY * 2) as f64
    );
    assert_eq!(
        capture
            .values(HTTP_RESPONSE_CONSTRUCTIONS, &[("route", INVALID_NAME)])
            .iter()
            .sum::<f64>(),
        1.0
    );
    assert!(capture.keys().len() <= HTTP_MAX_SERIES + 2);
}
