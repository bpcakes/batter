//! Run alone so no other test keeps a scoped tracing dispatcher installed.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test name locates failures")]

use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
};
use batter_core::lifecycle::ShutdownHandle;
use std::{
    pin::pin,
    sync::mpsc,
    task::{Context, Waker},
    time::Duration,
};
use tracing::{Dispatch, dispatcher};
use tracing_subscriber::{Registry, layer::Identity, prelude::*, registry::LookupSpan};

#[tokio::test(start_paused = true)]
async fn losing_the_last_scoped_dispatcher_does_not_allow_borrowed_replacement() {
    let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let budget = ResponseConstructionBudget::new(Duration::from_secs(1)).unwrap();
    let policy = RequestPolicy::new(control.operation_admission(), budget);
    let (tx, rx) = mpsc::channel();
    let handler = get(move |admitted: AdmittedRequest| async move {
        tx.send(admitted.interruption_responder().clone()).unwrap();
        tokio::task::yield_now().await;
        StatusCode::CREATED
    });
    let client = HttpBoundary::new(policy)
        .assemble(GuardedRouter::new().route("/", handler))
        .await
        .unwrap()
        .in_process();
    let mut pending = pin!(client.request(Request::new(Body::empty())));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(pending.as_mut().poll(&mut cx).is_pending());
    let responder = rx.try_recv().unwrap();

    let dispatch = Dispatch::new(Registry::default().with(Identity::new()));
    let (tx, events) = mpsc::channel();
    let parent_id = dispatcher::with_default(&dispatch, || {
        let parent = tracing::info_span!("parent");
        let child = tracing::info_span!(parent: &parent, "child");
        let registered = responder.observe_admission_response(move |answer| {
            tx.send(answer.status()).unwrap();
            drop(child);
        });
        assert!(registered.is_ok());
        parent.id().unwrap()
    });
    let registry = dispatch.downcast_ref::<Registry>().unwrap();
    assert!(registry.span(&parent_id).is_some());

    // Enter get_default while tracing must borrow the thread-local slot, then
    // let the other thread exit before the nested lookup takes the global path.
    let (ready, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _scope = dispatcher::set_default(&Dispatch::none());
        ready.send(()).unwrap();
        wait.recv().unwrap();
    });
    entered.recv().unwrap();
    let mut worker = Some(worker);
    let (tx, returned) = mpsc::channel();
    let replacement = dispatcher::get_default(|_| {
        release.send(()).unwrap();
        worker.take().unwrap().join().unwrap();
        let tx = tx.clone();
        responder.observe_admission_response(move |answer| tx.send(answer.status()).unwrap())
    })
    .expect_err("the local dispatcher is still borrowed");

    let response = pending.await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(events.try_recv().unwrap(), response.status());
    assert!(registry.span(&parent_id).is_none());
    assert!(returned.try_recv().is_err());
    replacement(&response);
    assert_eq!(returned.try_recv().unwrap(), response.status());
}
