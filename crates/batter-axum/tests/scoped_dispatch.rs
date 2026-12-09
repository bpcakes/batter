//! An aborted HTTP request destroys its nested spans under its own dispatch.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[path = "../../../test-support/capture.rs"]
mod capture;

use capture::Capture;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::instrument::WithSubscriber;

struct DropTrace(&'static str);

impl Drop for DropTrace {
    fn drop(&mut self) {
        tracing::info!(resource = self.0, "captured resource dropped");
    }
}

#[test]
fn aborted_http_request_destroys_nested_spans_without_cross_registry_panic() {
    use axum::{Router, body::Body, http::Request, middleware, routing::get};
    use batter_axum::{
        RequestPolicy, ResponseConstructionBudget,
        low_level::{operational_http, request_admission},
    };
    use batter_core::lifecycle::ShutdownHandle;
    use tower::ServiceExt;

    let scoped = Capture::new();
    let ambient = Capture::new();
    ambient.block_on(async {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started_tx)));
        let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
        approval.approve();
        let router = Router::new()
            .route(
                "/pending",
                get(move || {
                    let started = started.clone();
                    async move {
                        let _resource = DropTrace("http.resource");
                        started.lock().unwrap().take().unwrap().send(()).unwrap();
                        std::future::pending::<&'static str>().await
                    }
                }),
            )
            .layer(middleware::from_fn_with_state(
                RequestPolicy::new(
                    handle.operation_admission(),
                    ResponseConstructionBudget::new(Duration::from_secs(60)).unwrap(),
                ),
                request_admission,
            ))
            .layer(middleware::from_fn(operational_http));
        let task = tokio::spawn(
            router
                .oneshot(
                    Request::builder()
                        .uri("/pending")
                        .body(Body::empty())
                        .unwrap(),
                )
                .with_subscriber(scoped.dispatch.clone()),
        );
        started_rx.await.unwrap();
        task.abort();
        let error = task.await.unwrap_err();
        assert!(error.is_cancelled(), "{error}");
        assert!(!error.is_panic(), "{error}");
    });
    let text = scoped.text();
    assert_eq!(
        text.matches("operation boundary finished").count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches("HTTP response boundary finished").count(),
        1,
        "{text}"
    );
    assert!(text.contains("batter.http"), "{text}");
    assert!(text.contains("http_outcome=\"dropped\""), "{text}");
    assert!(text.contains("http.resource"), "{text}");
    assert!(ambient.text().is_empty(), "{}", ambient.text());
}
