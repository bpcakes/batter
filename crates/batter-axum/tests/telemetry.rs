//! HTTP telemetry records the actual status without untrusted request values.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "../../../test-support/capture.rs"]
mod capture;

use batter_core::operation::OperationContext;
use capture::Capture;
use std::{io, time::Duration};
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

#[tokio::test]
async fn http_observes_actual_failure_status_and_nested_context_without_untrusted_values() {
    use axum::{
        Extension, Router,
        body::Body,
        http::{Request, StatusCode},
        middleware,
        routing::any,
    };
    use batter_axum::{
        RequestPolicy, ResponseConstructionBudget,
        low_level::{operational_http, request_admission},
    };
    use batter_core::lifecycle::ShutdownHandle;
    use tower::ServiceExt;

    let capture = Capture::new();
    async {
        let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
        approval.approve();
        let router = Router::new()
            .route(
                "/records/{id}",
                any(
                    |Extension(context): Extension<OperationContext>| async move {
                        let result: Result<(), _> = context
                            .run("domain.load", |_| async {
                                tracing::info!("nested dependency called");
                                Err(io::Error::other("secret-provider-error"))
                            })
                            .await;
                        assert!(result.is_err());
                        (StatusCode::INTERNAL_SERVER_ERROR, "secret-response-body")
                    },
                ),
            )
            .layer(middleware::from_fn_with_state(
                RequestPolicy::new(
                    handle.operation_admission(),
                    ResponseConstructionBudget::new(Duration::from_secs(1)).unwrap(),
                ),
                request_admission,
            ))
            .layer(middleware::from_fn(operational_http));
        for method in ["GET", "SECRET-CUSTOM-METHOD"] {
            let request = Request::builder()
                .method(method)
                .uri("/records/secret-record-id?secret-query=value")
                .header("authorization", "secret-authorization")
                .header("x-request-id", "secret-client-request-id")
                .body(Body::empty())
                .unwrap();
            let response = router
                .clone()
                .oneshot(request)
                .instrument(tracing::info_span!(
                    "application.request",
                    request_id = "trusted-request-17"
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        }
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/secret-unmatched-path?secret-query=value")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    .with_subscriber(capture.dispatch.clone())
    .await;
    let text = capture.text();
    assert_http_completion_events(&text);
    for line in text
        .lines()
        .filter(|line| line.contains("nested dependency called"))
    {
        assert!(line.contains("application.request"), "{line}");
        assert!(line.contains("batter.http"), "{line}");
        assert!(line.contains("domain.load"), "{line}");
    }
    assert_eq!(text.matches("nested dependency called").count(), 2);
    for secret in ["secret-", "SECRET-CUSTOM-METHOD"] {
        assert!(!text.contains(secret), "{text}");
    }
}

fn assert_http_completion_events(text: &str) {
    let completions: Vec<_> = text
        .lines()
        .filter(|line| line.contains("HTTP response boundary finished"))
        .collect();
    assert_eq!(completions.len(), 3, "{text}");
    for line in &completions[..2] {
        assert!(line.contains("status=500"), "{line}");
        assert!(line.contains("http_outcome=\"server_error\""), "{line}");
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("route=\"/records/{id}\""), "{line}");
        assert!(line.contains("latency_ms="), "{line}");
        assert!(line.contains("trusted-request-17"), "{line}");
    }
    assert!(completions[0].contains("method=\"GET\""));
    assert!(completions[1].contains("method=\"OTHER\""));
    assert!(completions[2].contains("route=\"<unmatched>\""));
    assert!(completions[2].contains("status=404"));
    assert!(completions[2].contains("http_outcome=\"client_error\""));
    assert!(completions[2].contains("INFO"));
}

#[tokio::test]
async fn readiness_rejection_has_http_status_telemetry_before_any_handler_runs() {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        middleware,
        routing::get,
    };
    use batter_axum::{
        RequestPolicy, ResponseConstructionBudget,
        low_level::{operational_http, request_admission},
    };
    use batter_core::lifecycle::ShutdownHandle;
    use tower::ServiceExt;

    let capture = Capture::new();
    let router = Router::new()
        .route("/work", get(|| async { "must not execute" }))
        .layer(middleware::from_fn_with_state(
            RequestPolicy::new(
                ShutdownHandle::new_unapproved().operation_admission(),
                ResponseConstructionBudget::new(Duration::from_secs(1)).unwrap(),
            ),
            request_admission,
        ))
        .layer(middleware::from_fn(operational_http));
    let response = router
        .oneshot(Request::builder().uri("/work").body(Body::empty()).unwrap())
        .with_subscriber(capture.dispatch.clone())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let text = capture.text();
    let line = text
        .lines()
        .find(|line| line.contains("HTTP response boundary finished"))
        .unwrap();
    assert!(line.contains("status=503"), "{line}");
    assert!(line.contains("http_outcome=\"server_error\""), "{line}");
    assert!(!text.contains("http.response_construction"), "{text}");
}
