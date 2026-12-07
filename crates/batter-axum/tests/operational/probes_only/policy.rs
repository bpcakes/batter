//! Status, severity, response-header policy, and renderer-isolation enforcement
//! on `ProbeBoundary`.

use super::{assert_not_private, assert_private, body_text, completions, request};
use crate::capture::Capture;
use axum::{
    Extension,
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::IntoResponse,
};
use batter_axum::{
    HttpObservationLevel, ProbeBoundary, ProbePath, ReadinessDecision, ReadinessPolicy,
    browser::PrivateResponsePolicy, quota_observation::QuotaRecorder,
};
use batter_core::{lifecycle::ShutdownHandle, readiness::ReadinessUnreadyReason};
use tracing::Level;

#[test]
fn probe_boundary_enforces_status_severity_header_policy_and_renderer_isolation() {
    let capture = Capture::new();
    capture.block_on(async {
        let handle = ShutdownHandle::new_unapproved();
        let client = ProbeBoundary::rendered_liveness(ProbePath::new("/diag").unwrap(), |parts| {
            let mut probe_req = Request::from_parts(parts.clone(), Body::empty());
            assert!(QuotaRecorder::take(&mut probe_req).is_none());
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Extension(HttpObservationLevel(Level::TRACE)),
                [
                    (header::CACHE_CONTROL, "public"),
                    (
                        header::HeaderName::from_static("referrer-policy"),
                        "unsafe-url",
                    ),
                ],
                "diag",
            )
                .into_response()
        })
        .with_rendered_readiness(
            ProbePath::new("/ready").unwrap(),
            ReadinessPolicy::lifecycle_only(handle.status()),
            |decision, _| {
                assert_eq!(
                    decision,
                    ReadinessDecision::Unready(ReadinessUnreadyReason::Starting)
                );
                let mut response = (
                    StatusCode::OK,
                    Extension(ReadinessDecision::Ready),
                    Extension(HttpObservationLevel(Level::TRACE)),
                    "ready",
                )
                    .into_response();
                PrivateResponsePolicy::NoReferrer.apply(response.headers_mut());
                response
            },
        )
        .unwrap()
        .with_liveness(ProbePath::new("/live").unwrap())
        .unwrap()
        .with_response_policy(PrivateResponsePolicy::NoReferrer)
        .with_response_policy(PrivateResponsePolicy::SameOriginReferrer)
        .assemble()
        .in_process();

        let diag = client.request(request(Method::GET, "/diag")).await;
        assert_eq!(diag.status(), StatusCode::OK);
        assert_private(diag.headers(), "same-origin");
        assert_eq!(body_text(diag).await, "diag");

        let ready = client.request(request(Method::GET, "/ready")).await;
        assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            ready.extensions().get::<ReadinessDecision>(),
            Some(&ReadinessDecision::Unready(
                ReadinessUnreadyReason::Starting
            ))
        );
        assert_eq!(
            ready.extensions().get::<HttpObservationLevel>().unwrap().0,
            Level::INFO
        );
        assert_private(ready.headers(), "no-referrer");
        assert_eq!(body_text(ready).await, "ready");

        for (path, status) in [
            ("/live", StatusCode::OK),
            ("/missing", StatusCode::NOT_FOUND),
        ] {
            let response = client.request(request(Method::GET, path)).await;
            assert_eq!(response.status(), status);
            assert_private(response.headers(), "same-origin");
        }

        let plain = ProbeBoundary::liveness(ProbePath::new("/live").unwrap())
            .assemble()
            .in_process();
        for (method, path, status) in [
            (Method::GET, "/live", StatusCode::OK),
            (Method::POST, "/live", StatusCode::METHOD_NOT_ALLOWED),
            (Method::GET, "/missing", StatusCode::NOT_FOUND),
        ] {
            let response = plain.request(request(method, path)).await;
            assert_eq!(response.status(), status);
            assert_not_private(response.headers());
        }
    });

    let text = capture.text();
    let events = completions(&text);
    assert_eq!(events.len(), 7, "{text}");
    assert!(
        events
            .iter()
            .all(|event| event.trim_start().starts_with("INFO")),
        "{text}"
    );
    assert!(!text.contains("quota_outcome="), "{text}");
}
