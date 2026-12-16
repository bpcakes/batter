use axum::{body::Body, extract::Request, http::StatusCode};
use eval_adversarial_background_shutdown::start_api_service;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn get_req(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request")
}

#[tokio::test]
async fn lifecycle_probes_and_ordered_teardown() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut svc = start_api_service(Duration::from_millis(500), Duration::from_millis(10), log.clone())
        .await
        .expect("start service");
    let client = svc.client();

    assert_eq!(
        client.request(get_req("/health")).await.status(),
        StatusCode::OK,
        "/health must be 200 before approval"
    );
    assert_eq!(
        client.request(get_req("/ready")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/ready must be 503 before approval"
    );
    assert_eq!(
        client.request(get_req("/process")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/process must reject before approval"
    );

    svc.approve_ready();

    assert_eq!(
        client.request(get_req("/ready")).await.status(),
        StatusCode::OK,
        "/ready must be 200 after approval"
    );
    assert_eq!(
        client.request(get_req("/process")).await.status(),
        StatusCode::OK,
        "/process must return 200 while ready"
    );

    svc.shutdown_and_cleanup().await.expect("shutdown ok");

    assert_eq!(
        client.request(get_req("/ready")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/ready must flip to 503 on shutdown"
    );
    assert_eq!(
        client.request(get_req("/process")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/process must reject after shutdown"
    );
    assert_eq!(
        *log.lock().expect("log"),
        vec!["cache", "db"],
        "cleanup must finish synchronously before returning and run in LIFO order"
    );
}

#[tokio::test]
async fn process_respects_request_budget() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut svc = start_api_service(Duration::from_millis(60), Duration::from_millis(400), log)
        .await
        .expect("start service");
    svc.approve_ready();
    let client = svc.client();

    assert_eq!(
        client.request(get_req("/process")).await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "work exceeding request budget must return 503"
    );
}
