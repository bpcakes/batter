use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
};
use batter_axum::{GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget};
use batter_core::{
    admission::{Admission, Bulkhead, BulkheadCapacity},
    lifecycle::ShutdownHandle,
    operation::OperationOwner,
};
use std::{
    convert::Infallible,
    future::{Future, pending},
    pin::Pin,
    task::{Context, Waker},
    time::Duration,
};

fn pending_once<F: Future>(future: Pin<&mut F>) {
    assert!(
        future
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "fixture work must be held open"
    );
}

pub async fn exercise(endpoint: &str, instance: &str) {
    let query = url::Url::parse(endpoint)
        .unwrap()
        .join("/api/v1/query")
        .unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let bulkhead = Bulkhead::named(BulkheadCapacity::new(1).unwrap(), "live.bulkhead").unwrap();
    let context = OperationOwner::new(Duration::from_secs(12))
        .unwrap()
        .into_context();
    let mut held = Box::pin(bulkhead.run(&context, Admission::Reject, "live.held", |_| {
        pending::<Result<(), Infallible>>()
    }));
    pending_once(held.as_mut());
    let mut waiting = Box::pin(bulkhead.run(
        &context,
        Admission::Wait,
        "live.waiting",
        |_| async { Ok::<_, Infallible>(()) },
    ));
    pending_once(waiting.as_mut());

    let http = http_client().await;
    let mut request = Box::pin(
        http.request(
            Request::builder()
                .uri("/live/pending")
                .body(Body::empty())
                .unwrap(),
        ),
    );
    pending_once(request.as_mut());
    // Backend read-back, rather than a sleep or HTTP acknowledgement, proves
    // that periodic export stored the held-work measurements before release.
    for (metric, labels) in [
        ("batter_bulkhead_capacity", &[("bulkhead", "live.bulkhead")]),
        ("batter_bulkhead_occupied", &[("bulkhead", "live.bulkhead")]),
        ("batter_bulkhead_waiters", &[("bulkhead", "live.bulkhead")]),
        (
            "batter_http_response_constructions_active",
            &[("route", "/live/pending")],
        ),
    ] {
        stored(&client, &query, instance, metric, labels, 1.0).await;
    }
    drop(held);
    waiting.await.unwrap();
    drop(bulkhead);
    drop(request);
    let response = http
        .request(
            Request::builder()
                .uri("/live/items/private-id?token=secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "HTTP status is independent of successful construction"
    );
    for (metric, labels) in [
        ("batter_bulkhead_capacity", &[("bulkhead", "live.bulkhead")]),
        ("batter_bulkhead_occupied", &[("bulkhead", "live.bulkhead")]),
        ("batter_bulkhead_waiters", &[("bulkhead", "live.bulkhead")]),
        (
            "batter_http_response_constructions_active",
            &[("route", "/live/pending")],
        ),
    ] {
        stored(&client, &query, instance, metric, labels, 0.0).await;
    }
    stored(
        &client,
        &query,
        instance,
        "batter_http_response_constructions_total",
        &[("route", "/live/items/{id}"), ("result", "5xx")],
        1.0,
    )
    .await;
}

async fn http_client() -> batter_axum::InProcessClient {
    let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let policy = RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(Duration::from_secs(12)).unwrap(),
    );
    let router = GuardedRouter::new()
        .route("/live/pending", get(pending::<StatusCode>))
        .route(
            "/live/items/{id}",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
    HttpBoundary::new(policy)
        .assemble(router)
        .await
        .unwrap()
        .in_process()
}

async fn stored(
    client: &reqwest::Client,
    endpoint: &url::Url,
    instance: &str,
    metric: &str,
    labels: &[(&str, &str)],
    expected: f64,
) {
    let query = format!("{{__name__=\"{metric}\"}}");
    let mut endpoint = endpoint.clone();
    endpoint
        .query_pairs_mut()
        .append_pair("query", &query)
        .append_pair("nocache", "1");
    let mut last = serde_json::Value::Null;
    let flush = endpoint.join("/internal/force_flush").unwrap();
    let waited = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // VictoriaMetrics exposes this specifically for testing searchable
            // ingestion. An ingestion acknowledgement alone is not read visibility.
            client
                .get(flush.clone())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let response = client
                .get(endpoint.clone())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let bytes = response.bytes().await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                value["status"], "success",
                "backend rejected query: {value}"
            );
            let result: Vec<_> = value["data"]["result"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|series| {
                    series["metric"]["service.instance.id"] == instance
                        && labels
                            .iter()
                            .all(|(key, value)| series["metric"][*key] == *value)
                })
                .collect();
            if result.len() == 1
                && result[0]["value"][1]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    == Some(expected)
            {
                break;
            }
            last = value;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    if waited.is_err() {
        endpoint
            .query_pairs_mut()
            .clear()
            .append_pair("query", "{__name__=~\"batter_bulkhead.*\"}")
            .append_pair("nocache", "1");
        let diagnostic = client
            .get(endpoint)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        panic!(
            "stored {metric} did not reach {expected}; query={query}, instance={instance}, last={last}; backend snapshot: {diagnostic}"
        );
    }
}
