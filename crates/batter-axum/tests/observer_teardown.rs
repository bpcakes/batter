//! Isolate the last dispatcher release from concurrent tracing callsite registrations.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::get,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
};
use batter_core::lifecycle::ShutdownHandle;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tracing_subscriber::prelude::*;

struct PanickingLayer(Arc<AtomicBool>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PanickingLayer {}

impl Drop for PanickingLayer {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        panic!("subscriber released");
    }
}

#[tokio::test]
async fn releasing_the_last_observer_dispatcher_preserves_the_selected_response() {
    let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let budget = ResponseConstructionBudget::new(Duration::from_secs(1)).expect("valid budget");
    let policy = RequestPolicy::new(handle.operation_admission(), budget);
    let released = Arc::new(AtomicBool::new(false));
    let flag = released.clone();
    let handler = get(move |admitted: AdmittedRequest| async move {
        let responder = admitted.interruption_responder();
        let subscriber = tracing_subscriber::registry().with(PanickingLayer(flag));
        tracing::subscriber::with_default(subscriber, || {
            responder.observe_admission_response(|_| {});
        });
        let mut response = StatusCode::CREATED.into_response();
        responder.acknowledge_response(&mut response);
        response
    });
    let client = HttpBoundary::new(policy)
        .assemble(GuardedRouter::new().route("/", handler))
        .await
        .expect("valid route")
        .in_process();
    let response = client.request(Request::new(Body::empty())).await;
    assert!(
        released.load(Ordering::SeqCst),
        "the subscriber was retained"
    );
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "the receipt was lost"
    );
}
