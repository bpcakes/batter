use super::{BUDGET, policy, request};
use crate::capture::test_dispatch;
use axum::{http::StatusCode, routing::get};
use batter_axum::{AdmittedRequest, GuardedRouter, HttpBoundary};
use std::sync::{Arc, Mutex};
use tracing_subscriber::{prelude::*, registry::LookupSpan};

#[derive(Clone, Default)]
struct ClosedSpans(Arc<Mutex<Vec<&'static str>>>);

impl<S> tracing_subscriber::Layer<S> for ClosedSpans
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let name = ctx.metadata(&id).unwrap().name();
        self.0.lock().unwrap().push(name);
    }
}

#[tokio::test(start_paused = true)]
async fn borrowed_registration_preserves_the_observer_and_allows_retry_after_the_borrow() {
    for retry in [false, true] {
        let closed = ClosedSpans::default();
        let dispatch = test_dispatch::new(tracing_subscriber::registry().with(closed.clone()));
        let handler = get(move |admitted: AdmittedRequest| async move {
            let responder = admitted.interruption_responder();
            tracing::dispatcher::with_default(&dispatch, || {
                let parent = tracing::info_span!("parent");
                let child = tracing::info_span!(parent: &parent, "child");
                let original = responder.observe_admission_response(move |_| {
                    drop(tracing::info_span!("original"));
                    drop(child);
                });
                assert!(original.is_ok());
                drop(parent);
                let replacement = tracing::dispatcher::get_default(|_| {
                    responder
                        .observe_admission_response(|_| drop(tracing::info_span!("replacement")))
                        .expect_err("the current dispatcher is borrowed")
                });
                if retry {
                    assert!(responder.observe_admission_response(replacement).is_ok());
                }
            });
            StatusCode::CREATED
        });
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(GuardedRouter::new().route("/work", handler))
            .await
            .unwrap()
            .in_process();
        let response = client.request(request("GET", "/work")).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let expected = if retry {
            ["child", "parent", "replacement"]
        } else {
            ["original", "child", "parent"]
        };
        assert_eq!(*closed.0.lock().unwrap(), expected, "retry={retry}");
    }
}

#[tokio::test(start_paused = true)]
async fn registration_closes_before_notification() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handler = get(move |admitted: AdmittedRequest| async move {
        let responder = admitted.interruption_responder().clone();
        let registered = admitted
            .interruption_responder()
            .observe_admission_response(move |_| {
                let rejected = responder.observe_admission_response(|_| {}).is_err();
                tx.send((rejected, responder)).unwrap();
            });
        assert!(registered.is_ok());
        StatusCode::CREATED
    });
    let client = HttpBoundary::new(policy(BUDGET))
        .assemble(GuardedRouter::new().route("/work", handler))
        .await
        .unwrap()
        .in_process();
    let response = client.request(request("GET", "/work")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let (rejected, responder) = rx.try_recv().unwrap();
    assert!(rejected);
    assert!(responder.observe_admission_response(|_| {}).is_err());
}

#[tokio::test(start_paused = true)]
async fn abandonment_closes_registration_while_a_replaced_observer_is_dropping() {
    use std::{
        sync::mpsc,
        task::{Context, Waker},
        time::Duration,
    };

    struct PauseOnDrop {
        entered: mpsc::Sender<()>,
        resume: mpsc::Receiver<()>,
    }

    impl Drop for PauseOnDrop {
        fn drop(&mut self) {
            let _ = self.entered.send(());
            let _ = self.resume.recv_timeout(Duration::from_secs(10));
        }
    }

    let (tx, rx) = mpsc::channel();
    let handler = get(move |admitted: AdmittedRequest| async move {
        tx.send(admitted.interruption_responder().clone()).unwrap();
        std::future::pending::<StatusCode>().await
    });
    let client = HttpBoundary::new(policy(BUDGET))
        .assemble(GuardedRouter::new().route("/work", handler))
        .await
        .unwrap()
        .in_process();
    let mut pending = Box::pin(client.request(request("GET", "/work")));
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let responder = rx.try_recv().unwrap();

    let (entered, paused) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let pause = PauseOnDrop { entered, resume };
    assert!(
        responder
            .observe_admission_response(move |_| drop(pause))
            .is_ok()
    );
    let other = responder.clone();
    let (notify, observed) = mpsc::channel();
    let replacement = std::thread::spawn(move || {
        other
            .observe_admission_response(move |_| notify.send(()).unwrap())
            .is_ok()
    });
    paused.recv_timeout(Duration::from_secs(5)).unwrap();

    drop(pending);
    let at_abandonment = observed.try_recv();
    let late = responder.observe_admission_response(|_| {});
    release.send(()).unwrap();
    assert!(replacement.join().unwrap());
    assert!(
        late.is_err(),
        "the request was abandoned before registration"
    );
    assert_eq!(at_abandonment, Err(mpsc::TryRecvError::Disconnected));
}
