//! Probes-only worker health servers assembled through `ProbeBoundary` without
//! `low_level`, `RequestPolicy`, `OperationAdmission`, or `GuardedRouter`.

mod policy;
mod serving;

use crate::capture::Capture;
use axum::{
    Json,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use batter_axum::{
    CorrelationId, HttpObservationLevel, InProcessClient, ProbeBoundary, ProbePath,
    ReadinessDecision, ReadinessPolicy, RequestInterruptionResponder,
    browser::PrivateResponsePolicy, default_readiness_level, readiness_status,
};
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{LifecycleStatus, Readiness, ShutdownBudget, Supervisor},
    operation::OperationContext,
    readiness::{ReadinessCondition, ReadinessUnreadyReason},
};
use serde::Serialize;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

const SECOND: Duration = Duration::from_secs(1);

#[derive(Serialize)]
struct CapabilitiesReport {
    lifecycle: &'static str,
    signing_lease: bool,
    encryption_lease: bool,
    admitted: bool,
    request_id: Option<String>,
}

#[derive(Clone, Copy)]
enum LeaseState {
    Neither,
    SigningOnly,
    Both,
}

impl LeaseState {
    const fn flags(self) -> (bool, bool) {
        match self {
            Self::Neither => (false, false),
            Self::SigningOnly => (true, false),
            Self::Both => (true, true),
        }
    }
}

#[derive(Clone, Copy)]
struct ExpectedState(ReadinessDecision, &'static str, LeaseState);

struct ExpectedEvent {
    id: String,
    level: &'static str,
    route: &'static str,
    status: u16,
}

#[derive(Clone, Default)]
struct LeaseObservers {
    signing: Arc<AtomicBool>,
    encryption: Arc<AtomicBool>,
}

impl LeaseObservers {
    fn signing_condition() -> ReadinessCondition {
        ReadinessCondition::new("signing-lease").unwrap()
    }

    fn encryption_condition() -> ReadinessCondition {
        ReadinessCondition::new("encryption-lease").unwrap()
    }

    fn readiness(&self, status: LifecycleStatus) -> ReadinessPolicy<std::convert::Infallible> {
        let (signing, encryption) = (self.signing.clone(), self.encryption.clone());
        ReadinessPolicy::lifecycle_only(status)
            .with_condition(Self::signing_condition(), move || {
                signing.load(Ordering::Acquire)
            })
            .with_condition(Self::encryption_condition(), move || {
                encryption.load(Ordering::Acquire)
            })
    }

    fn render_capabilities(&self, status: LifecycleStatus, parts: &Parts) -> Response {
        let lifecycle = match status.readiness() {
            Readiness::Starting => "starting",
            Readiness::Ready => "ready",
            Readiness::Draining => "draining",
            Readiness::Stopped => "stopped",
        };
        let admitted = parts.extensions.get::<OperationContext>().is_some()
            || parts
                .extensions
                .get::<RequestInterruptionResponder>()
                .is_some();
        let request_id = parts
            .extensions
            .get::<CorrelationId>()
            .map(ToString::to_string);
        Json(CapabilitiesReport {
            lifecycle,
            signing_lease: self.signing.load(Ordering::Acquire),
            encryption_lease: self.encryption.load(Ordering::Acquire),
            admitted,
            request_id,
        })
        .into_response()
    }
}

fn worker_health_boundary(
    status: LifecycleStatus,
    leases: &LeaseObservers,
) -> batter_axum::AssembledHttp {
    let (report_leases, report_status) = (leases.clone(), status.clone());
    ProbeBoundary::readiness(
        ProbePath::new("/health/ready").unwrap(),
        leases.readiness(status),
    )
    .with_rendered_liveness(
        ProbePath::new("/health/capabilities").unwrap(),
        move |parts| report_leases.render_capabilities(report_status.clone(), parts),
    )
    .unwrap()
    .with_response_policy(PrivateResponsePolicy::NoReferrer)
    .assemble()
}

fn request(method: Method, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("x-request-id", "forged-inbound-id")
        .body(Body::empty())
        .unwrap()
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn assert_private(headers: &HeaderMap, referrer: &str) {
    assert_eq!(headers[header::CACHE_CONTROL], "no-store", "{headers:?}");
    assert_eq!(headers["referrer-policy"], referrer, "{headers:?}");
    assert_eq!(headers["x-content-type-options"], "nosniff", "{headers:?}");
    for name in ["cache-control", "referrer-policy", "x-content-type-options"] {
        assert_eq!(
            headers.get_all(name).iter().count(),
            1,
            "{name}: {headers:?}"
        );
    }
}

fn assert_not_private(headers: &HeaderMap) {
    for name in ["cache-control", "referrer-policy", "x-content-type-options"] {
        assert!(!headers.contains_key(name), "{name}: {headers:?}");
    }
}

fn generated_id(headers: &HeaderMap) -> String {
    let id = headers["x-request-id"].to_str().unwrap().to_owned();
    assert_ne!(id, "forged-inbound-id");
    assert_eq!(id.len(), 36, "{id}");
    id
}

fn completions(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.contains("HTTP response boundary finished"))
        .collect()
}

async fn check_readiness(
    client: &InProcessClient,
    decision: ReadinessDecision,
    events: &mut Vec<ExpectedEvent>,
) {
    let status = readiness_status(decision);
    let level = default_readiness_level(decision);
    for method in [Method::GET, Method::HEAD] {
        let response = client.request(request(method, "/health/ready")).await;
        let id = generated_id(response.headers());
        assert_eq!(response.status(), status);
        assert_eq!(
            response.extensions().get::<ReadinessDecision>(),
            Some(&decision)
        );
        assert_eq!(
            response
                .extensions()
                .get::<HttpObservationLevel>()
                .unwrap()
                .0,
            level
        );
        assert_private(response.headers(), "no-referrer");
        assert!(body_text(response).await.is_empty());
        events.push(ExpectedEvent {
            id,
            level: level.as_str(),
            route: "/health/ready",
            status: status.as_u16(),
        });
    }
}

async fn check_capabilities(
    client: &InProcessClient,
    state: ExpectedState,
    events: &mut Vec<ExpectedEvent>,
) {
    for method in [Method::GET, Method::HEAD] {
        let response = client
            .request(request(method.clone(), "/health/capabilities"))
            .await;
        let id = generated_id(response.headers());
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_private(response.headers(), "no-referrer");
        let body = body_text(response).await;
        if method == Method::HEAD {
            assert!(body.is_empty(), "{body}");
        } else {
            let (signing, encryption) = state.2.flags();
            assert_eq!(
                body,
                format!(
                    r#"{{"lifecycle":"{}","signing_lease":{signing},"encryption_lease":{encryption},"admitted":false,"request_id":"{id}"}}"#,
                    state.1
                )
            );
        }
        events.push(ExpectedEvent {
            id,
            level: "INFO",
            route: "/health/capabilities",
            status: 200,
        });
    }
}

async fn check_rejections_and_unmatched(client: &InProcessClient, events: &mut Vec<ExpectedEvent>) {
    for path in ["/health/ready", "/health/capabilities"] {
        for method in [Method::POST, Method::OPTIONS] {
            let response = client.request(request(method, path)).await;
            let id = generated_id(response.headers());
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()[header::ALLOW], "GET,HEAD");
            assert_private(response.headers(), "no-referrer");
            assert!(body_text(response).await.is_empty());
            events.push(ExpectedEvent {
                id,
                level: "INFO",
                route: path,
                status: 405,
            });
        }
    }
    for method in [Method::GET, Method::POST] {
        let response = client.request(request(method, "/missing")).await;
        let id = generated_id(response.headers());
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_private(response.headers(), "no-referrer");
        assert!(body_text(response).await.is_empty());
        events.push(ExpectedEvent {
            id,
            level: "INFO",
            route: "<unmatched>",
            status: 404,
        });
    }
}

async fn check_worker_surface(
    client: &InProcessClient,
    state: ExpectedState,
    events: &mut Vec<ExpectedEvent>,
) {
    check_readiness(client, state.0, events).await;
    check_capabilities(client, state, events).await;
    check_rejections_and_unmatched(client, events).await;
}

fn assert_observed_events(text: &str, expected_events: &[ExpectedEvent]) {
    let observed = completions(text);
    assert_eq!(observed.len(), expected_events.len(), "{text}");
    for (event, expected) in observed.iter().zip(expected_events) {
        assert!(event.trim_start().starts_with(expected.level), "{event}");
        assert!(
            event.contains(&format!("request_id=\"{}\"", expected.id)),
            "{event}"
        );
        assert!(
            event.contains(&format!("route=\"{}\"", expected.route)),
            "{event}"
        );
        assert!(
            event.contains(&format!("status={}", expected.status)),
            "{event}"
        );
    }
}

async fn drive_worker_lifecycle() -> Vec<ExpectedEvent> {
    let cleanup = CleanupBudget::new(SECOND, SECOND, SECOND).unwrap();
    let mut supervisor =
        Supervisor::new(ShutdownBudget::new(SECOND, SECOND, SECOND, cleanup).unwrap());
    let control = supervisor.handle();
    let (ack_tx, ack_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    supervisor
        .register("worker", move |signal| async move {
            let running = signal.acknowledge_started();
            ack_tx.send(()).unwrap();
            release_rx.await.unwrap();
            running.draining().await;
            Ok(running.stopped())
        })
        .unwrap();
    let leases = LeaseObservers::default();
    let client = worker_health_boundary(control.status(), &leases).in_process();
    let mut events = Vec::new();
    let unready = ReadinessDecision::Unready;

    let starting = ExpectedState(
        unready(ReadinessUnreadyReason::Starting),
        "starting",
        LeaseState::Neither,
    );
    check_worker_surface(&client, starting, &mut events).await;
    let pending = supervisor.start_unapproved();
    ack_rx.await.unwrap();
    check_worker_surface(&client, starting, &mut events).await;

    let running = pending.approve_readiness();
    control.status().wait_ready().await.unwrap();
    let missing_signing = unready(ReadinessUnreadyReason::Condition(
        LeaseObservers::signing_condition(),
    ));
    check_worker_surface(
        &client,
        ExpectedState(missing_signing, "ready", LeaseState::Neither),
        &mut events,
    )
    .await;

    leases.signing.store(true, Ordering::Release);
    let missing_encryption = unready(ReadinessUnreadyReason::Condition(
        LeaseObservers::encryption_condition(),
    ));
    check_worker_surface(
        &client,
        ExpectedState(missing_encryption, "ready", LeaseState::SigningOnly),
        &mut events,
    )
    .await;

    leases.encryption.store(true, Ordering::Release);
    check_worker_surface(
        &client,
        ExpectedState(ReadinessDecision::Ready, "ready", LeaseState::Both),
        &mut events,
    )
    .await;

    control.request();
    let draining = unready(ReadinessUnreadyReason::Draining);
    check_worker_surface(
        &client,
        ExpectedState(draining, "draining", LeaseState::Both),
        &mut events,
    )
    .await;

    release_tx.send(()).unwrap();
    assert!(running.wait().await.unwrap().is_success());
    let stopped = unready(ReadinessUnreadyReason::Stopped);
    check_worker_surface(
        &client,
        ExpectedState(stopped, "stopped", LeaseState::Both),
        &mut events,
    )
    .await;
    events
}

#[test]
fn worker_health_server_serves_readiness_capabilities_headers_and_observation_across_lifecycle() {
    let capture = Capture::new();
    let expected_events = capture.block_on(drive_worker_lifecycle());
    assert_observed_events(&capture.text(), &expected_events);
}
