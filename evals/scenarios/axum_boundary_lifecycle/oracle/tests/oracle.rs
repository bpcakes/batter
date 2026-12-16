use axum::{body::Body, extract::Request, http::StatusCode};
use batter::cleanup::CleanupBudget;
use eval_axum_boundary_lifecycle::build_service;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn get_req(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request")
}

#[tokio::test]
async fn readiness_gating_and_shutdown_rejection() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let parts = build_service(Duration::from_millis(500), Duration::from_millis(10), log.clone())
        .await
        .expect("build service");
    let client = parts.http.in_process();

    assert_eq!(
        client.request(get_req("/live")).await.status(),
        StatusCode::OK,
        "/live must be 200 before readiness approval"
    );
    assert_eq!(
        client.request(get_req("/ready")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/ready must be 503 before readiness approval"
    );
    assert_eq!(
        client.request(get_req("/work")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/work must reject before readiness approval"
    );

    parts.approval.approve();

    assert_eq!(
        client.request(get_req("/ready")).await.status(),
        StatusCode::OK,
        "/ready must be 200 after readiness approval"
    );
    assert_eq!(
        client.request(get_req("/work")).await.status(),
        StatusCode::OK,
        "/work must succeed while ready and within budget"
    );

    parts.shutdown.request();

    assert_eq!(
        client.request(get_req("/ready")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/ready must flip to 503 immediately on shutdown"
    );
    assert_eq!(
        client.request(get_req("/work")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/work must reject new requests during drain"
    );

    let budget = CleanupBudget::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
        Duration::from_secs(1),
    )
    .expect("cleanup budget");
    let report = parts.cleanup.close(budget).await;
    assert!(report.is_success(), "cleanup close must succeed");
    assert_eq!(
        *log.lock().expect("log"),
        vec!["pool", "cache"],
        "cleanup finalizers must run in LIFO order"
    );
}

#[tokio::test]
async fn request_budget_enforces_deadline() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let parts = build_service(Duration::from_millis(60), Duration::from_millis(400), log)
        .await
        .expect("build service");
    parts.approval.approve();
    let client = parts.http.in_process();

    let resp = client.request(get_req("/work")).await;
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "work exceeding request budget must fail with 503"
    );
}
