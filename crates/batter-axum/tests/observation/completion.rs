use super::{
    capture::Capture,
    support::{Boundary, request},
};
use axum::{
    Extension, Router,
    body::to_bytes,
    extract::Request,
    http::{Extensions, StatusCode},
    middleware::{self, Next},
    response::IntoResponse,
    routing::get,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, HttpFailure, RequestInterruptionResponder,
    RequestPolicy, ResponseConstructionBudget,
};
use batter_core::{lifecycle::ShutdownHandle, operation::Interruption};
use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, advance},
};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;

#[path = "acknowledgement.rs"]
mod acknowledgement;

#[path = "rule_acknowledgement.rs"]
mod rule_acknowledgement;

const BUDGET: Duration = Duration::from_micros(10_500);
const WORK: Duration = Duration::from_millis(4);

fn elapse_in_poll(time: Duration) {
    // Awaiting advance would yield to the deadline timer before the handler returns.
    let start = Instant::now();
    let mut tick = pin!(advance(time));
    let _ = tick.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert_eq!(start.elapsed(), time);
}

fn policy(budget: Duration) -> RequestPolicy {
    let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(budget).unwrap(),
    )
}

#[tokio::test(start_paused = true)]
async fn delayed_resume_at_or_past_response_budget_renders_interruption() {
    for delay_us in [10_000_u64, 10_500, 10_750, 11_500] {
        let capture = Capture::new();
        let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
        approval.approve();
        let renders = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&renders);
        let policy = RequestPolicy::new(
            handle.operation_admission(),
            ResponseConstructionBudget::new(BUDGET).unwrap(),
        )
        .with_failure_renderer(move |reason, _| {
            assert_eq!(reason, HttpFailure::DeadlineExceeded);
            calls.fetch_add(1, Ordering::SeqCst);
            (StatusCode::SERVICE_UNAVAILABLE, "expired").into_response()
        });
        let client = HttpBoundary::new(policy)
            .assemble(GuardedRouter::new().route(
                "/work",
                get(|| async move {
                    tokio::time::sleep(WORK).await;
                    "ok"
                }),
            ))
            .await
            .unwrap()
            .in_process();

        let mut req = Box::pin(
            client
                .request(request("GET", "/work"))
                .with_subscriber(capture.dispatch.clone()),
        );
        let start = Instant::now();
        let first = poll_fn(|cx| Poll::Ready(req.as_mut().poll(cx))).await;
        assert!(first.is_pending());
        let delay = Duration::from_micros(delay_us);
        advance(delay).await;
        tokio::task::yield_now().await;
        let response = req.await;
        assert_eq!(start.elapsed(), delay);

        let text = capture.text();
        let operations: Vec<_> = text
            .lines()
            .filter(|line| line.contains("operation boundary finished"))
            .collect();
        assert_eq!(operations.len(), 1, "{text}");

        if delay < BUDGET {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(renders.load(Ordering::SeqCst), 0);
            assert_eq!(
                &to_bytes(response.into_body(), 128).await.unwrap()[..],
                b"ok"
            );
            assert!(operations[0].contains("outcome=\"succeeded\""), "{text}");
            super::support::assert_completion(&text, 200, "completed", "/work", "GET");
        } else {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(renders.load(Ordering::SeqCst), 1);
            assert_eq!(
                &to_bytes(response.into_body(), 128).await.unwrap()[..],
                b"expired"
            );
            assert!(
                operations[0].contains("outcome=\"deadline_exceeded\""),
                "{text}"
            );
            super::support::assert_completion(&text, 503, "server_error", "/work", "GET");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_handler_crossing_deadline_in_final_poll_renders_interruption_once() {
    for render_inside in [false, true] {
        let capture = Capture::new();
        let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
        approval.approve();
        let renders = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&renders);
        let budget = ResponseConstructionBudget::new(Duration::from_millis(10)).unwrap();
        let policy = RequestPolicy::new(handle.operation_admission(), budget)
            .with_failure_renderer(move |reason, _| {
                assert_eq!(reason, HttpFailure::DeadlineExceeded);
                calls.fetch_add(1, Ordering::SeqCst);
                (StatusCode::SERVICE_UNAVAILABLE, "expired").into_response()
            });
        let client = HttpBoundary::new(policy)
            .assemble(GuardedRouter::new().route(
                "/work",
                get(move |admitted: AdmittedRequest| async move {
                    assert!(admitted.context().check().is_ok());
                    elapse_in_poll(Duration::from_millis(11));
                    assert_eq!(
                        admitted.context().check(),
                        Err(Interruption::DeadlineExceeded)
                    );
                    if render_inside {
                        admitted
                            .interruption_responder()
                            .render(Interruption::DeadlineExceeded)
                    } else {
                        "ok".into_response()
                    }
                }),
            ))
            .await
            .unwrap()
            .in_process();

        let response = client
            .request(request("GET", "/work"))
            .with_subscriber(capture.dispatch.clone())
            .await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert_eq!(
            &to_bytes(response.into_body(), 128).await.unwrap()[..],
            b"expired"
        );
        let text = capture.text();
        let operations: Vec<_> = text
            .lines()
            .filter(|line| line.contains("operation boundary finished"))
            .collect();
        assert_eq!(operations.len(), 1, "{text}");
        assert!(
            operations[0].contains("outcome=\"deadline_exceeded\""),
            "{text}"
        );
        super::support::assert_completion(&text, 503, "server_error", "/work", "GET");
    }
}

#[tokio::test(start_paused = true)]
async fn discarded_late_response_drops_before_rendering_interruption() {
    #[derive(Clone)]
    struct ResponseDropGuard(Arc<AtomicBool>);
    impl Drop for ResponseDropGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let response_dropped = Arc::new(AtomicBool::new(false));
    let dropped_before_render = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&response_dropped);
    let recorded = Arc::clone(&dropped_before_render);
    let budget = ResponseConstructionBudget::new(Duration::from_millis(10)).unwrap();
    let policy = RequestPolicy::new(handle.operation_admission(), budget).with_failure_renderer(
        move |reason, _| {
            assert_eq!(reason, HttpFailure::DeadlineExceeded);
            recorded.store(seen.load(Ordering::SeqCst), Ordering::SeqCst);
            (StatusCode::SERVICE_UNAVAILABLE, "expired").into_response()
        },
    );
    let guard_flag = Arc::clone(&response_dropped);
    let client = HttpBoundary::new(policy)
        .assemble(GuardedRouter::new().route(
            "/work",
            get(move |admitted: AdmittedRequest| async move {
                assert!(admitted.context().check().is_ok());
                elapse_in_poll(Duration::from_millis(10));
                let mut response = "ok".into_response();
                response
                    .extensions_mut()
                    .insert(ResponseDropGuard(guard_flag));
                response
            }),
        ))
        .await
        .unwrap()
        .in_process();

    let response = client.request(request("GET", "/work")).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response_dropped.load(Ordering::SeqCst));
    assert!(dropped_before_render.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn observer_sees_the_selected_response_once_even_when_admission_replaces_it() {
    for late in [false, true] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handler = get(move |admitted: AdmittedRequest| async move {
            assert!(
                admitted
                    .interruption_responder()
                    .observe_admission_response(move |answer| {
                        tx.send(answer.status()).unwrap();
                    })
                    .is_ok()
            );
            if late {
                elapse_in_poll(BUDGET);
            }
            StatusCode::CREATED
        });
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(GuardedRouter::new().route("/work", handler))
            .await
            .unwrap()
            .in_process();
        let response = client.request(request("GET", "/work")).await;
        let expected = if late {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::CREATED
        };
        assert_eq!(response.status(), expected);
        assert_eq!(rx.try_recv().unwrap(), expected);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn an_outer_observer_survives_nested_admission_and_extension_merges() {
    for fresh in [false, true] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let inner_tx = tx.clone();
        let inner = Router::new().route(
            "/work",
            get(
                move |Extension(inner): Extension<RequestInterruptionResponder>| async move {
                    assert!(
                        inner
                            .observe_admission_response(move |answer| {
                                inner_tx.send(answer.status()).unwrap()
                            })
                            .is_ok()
                    );
                    elapse_in_poll(BUDGET);
                    StatusCode::CREATED
                },
            ),
        );
        let app = Boundary::Admission
            .apply(inner, policy(BUDGET * 2))
            .layer(middleware::from_fn(
                move |Extension(outer): Extension<RequestInterruptionResponder>,
                      snapshot: Extensions,
                      mut req: Request,
                      next: Next| {
                    let tx = tx.clone();
                    async move {
                        assert!(
                            outer
                                .observe_admission_response(move |answer| {
                                    tx.send(answer.status()).unwrap()
                                })
                                .is_ok()
                        );
                        if fresh {
                            req = request("GET", "/work");
                        }
                        req.extensions_mut().extend(snapshot);
                        let response = next.run(req).await;
                        assert_eq!(response.status(), StatusCode::CREATED);
                        response
                    }
                },
            ));
        let response = Boundary::Admission
            .apply(app, policy(BUDGET))
            .oneshot(request("GET", "/work"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(rx.try_recv().unwrap(), StatusCode::CREATED);
        assert_eq!(rx.try_recv().unwrap(), response.status());
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn panicking_observer_replacement_and_notification_preserve_the_response() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("discarded observer");
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handler = get(move |admitted: AdmittedRequest| async move {
        let responder = admitted.interruption_responder();
        let capture = PanicOnDrop;
        assert!(
            responder
                .observe_admission_response(move |_| drop(capture))
                .is_ok()
        );
        assert!(
            responder
                .observe_admission_response(move |answer| {
                    tx.send(answer.status()).unwrap();
                    panic!("observer callback");
                })
                .is_ok()
        );
        StatusCode::CREATED
    });
    let client = HttpBoundary::new(policy(BUDGET))
        .assemble(GuardedRouter::new().route("/work", handler))
        .await
        .unwrap()
        .in_process();
    let response = client.request(request("GET", "/work")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(rx.try_recv().unwrap(), response.status());
}

#[tokio::test(start_paused = true)]
async fn observers_run_and_release_parented_spans_under_the_registration_dispatcher() {
    struct CaptureGuard {
        _child: tracing::Span,
    }
    impl Drop for CaptureGuard {
        fn drop(&mut self) {
            tracing::info!("observer released");
        }
    }
    #[derive(Clone, Copy, Debug)]
    enum Finish {
        Notify,
        Replace,
        Abandon,
    }

    for finish in [Finish::Notify, Finish::Replace, Finish::Abandon] {
        let admission = Capture::new();
        let registration = Capture::new();
        let dispatch = registration.dispatch.clone();
        let handler = get(move |admitted: AdmittedRequest| async move {
            let responder = admitted.interruption_responder();
            tracing::dispatcher::with_default(&dispatch, || {
                let parent = tracing::info_span!("observer_parent");
                let guard = CaptureGuard {
                    _child: tracing::info_span!(parent: &parent, "observer_child"),
                };
                assert!(
                    responder
                        .observe_admission_response(move |_| {
                            tracing::info!("observer notified");
                            drop(guard);
                        })
                        .is_ok()
                );
            });
            match finish {
                Finish::Notify => {}
                Finish::Replace => assert!(responder.observe_admission_response(|_| {}).is_ok()),
                Finish::Abandon => std::future::pending().await,
            }
            StatusCode::CREATED
        });
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(GuardedRouter::new().route("/work", handler))
            .await
            .unwrap()
            .in_process();
        let mut future = Box::pin(
            client
                .request(request("GET", "/work"))
                .with_subscriber(admission.dispatch.clone()),
        );
        if matches!(finish, Finish::Abandon) {
            assert!(
                poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            drop(future);
        } else {
            assert_eq!(future.await.status(), StatusCode::CREATED);
        }
        let text = registration.text();
        assert_eq!(
            text.matches("observer released").count(),
            1,
            "{finish:?} {text}"
        );
        assert_eq!(
            text.contains("observer notified"),
            matches!(finish, Finish::Notify),
            "{finish:?} {text}"
        );
        assert!(!admission.text().contains("observer released"));
    }
}

#[path = "registration.rs"]
mod registration;
