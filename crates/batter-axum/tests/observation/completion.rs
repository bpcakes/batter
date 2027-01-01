use super::{
    capture::Capture,
    support::{Boundary, request},
};
use axum::{
    Extension, Router,
    body::{Body, Bytes, HttpBody, to_bytes},
    extract::Request,
    http::{Extensions, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, HttpFailure, RequestInterruptionResponder,
    RequestPolicy, ResponseConstructionBudget,
};
use batter_core::{lifecycle::ShutdownHandle, operation::Interruption};
use http_body::Frame;
use std::{
    future::{Future, poll_fn},
    pin::{Pin, pin},
    sync::{
        Arc, Mutex, OnceLock,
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
async fn response_observer_sees_acknowledged_status_or_replacement_at_deadline() {
    for committed in [true, false] {
        let saved = Arc::new(OnceLock::<Extensions>::new());
        let inner = policy(BUDGET * 2);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(
                GuardedRouter::new().route(
                    "/work",
                    get(move |request: AdmittedRequest| async move {
                        elapse_in_poll(BUDGET);
                        let mut response = (StatusCode::CREATED, "receipt").into_response();
                        if let Some(previous) = saved.get() {
                            response.extensions_mut().extend(previous.clone());
                        } else if committed {
                            request
                                .interruption_responder()
                                .acknowledge_response(&mut response);
                            saved.set(response.extensions().clone()).unwrap();
                        }
                        request.interruption_responder().observe_admission_response(
                            move |answer| {
                                tx.send(answer.status()).unwrap();
                            },
                        );
                        response
                    })
                    .layer(middleware::from_fn_with_state(
                        inner,
                        batter_axum::low_level::request_admission,
                    )),
                ),
            )
            .await
            .unwrap()
            .in_process();
        let response = client.request(request("GET", "/work")).await;
        let expected = if committed {
            StatusCode::CREATED
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(response.status(), expected);
        assert_eq!(rx.try_recv().unwrap(), expected);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        if committed {
            let unrelated = client.request(request("GET", "/work")).await;
            assert_eq!(unrelated.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(rx.try_recv().unwrap(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                &to_bytes(response.into_body(), 128).await.unwrap()[..],
                b"receipt"
            );
        }
    }
}

fn receipt(responder: &RequestInterruptionResponder) -> Response {
    let mut response = StatusCode::CREATED.into_response();
    responder.acknowledge_response(&mut response);
    response
}

#[tokio::test(start_paused = true)]
async fn merging_receipt_metadata_neither_creates_nor_erases_an_acknowledgement() {
    for (cloned, acknowledged) in [(false, false), (true, false), (false, true), (true, true)] {
        let handler = get(move |admitted: AdmittedRequest| async move {
            let responder = admitted.interruption_responder();
            let mut first = (StatusCode::CREATED, "first").into_response();
            responder.acknowledge_response(&mut first);
            let (parts, body) = first.into_parts();
            let metadata = if cloned {
                parts.extensions.clone()
            } else {
                parts.extensions
            };
            // The first body remains live through selection, even when its metadata moves.
            responder.observe_admission_response(move |_| drop(body));
            let mut second = (StatusCode::CREATED, "fresh").into_response();
            if acknowledged {
                responder.acknowledge_response(&mut second);
            }
            elapse_in_poll(BUDGET);
            (metadata, second).into_response()
        });
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(GuardedRouter::new().route("/work", handler))
            .await
            .unwrap()
            .in_process();
        let response = client.request(request("GET", "/work")).await;
        if acknowledged {
            assert_eq!(response.status(), StatusCode::CREATED, "cloned={cloned}");
            assert_eq!(to_bytes(response.into_body(), 128).await.unwrap(), "fresh");
        } else {
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "cloned={cloned}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn merging_receipt_extensions_preserves_rendered_cancellation_at_the_deadline() {
    for cloned in [false, true] {
        let capture = Capture::new();
        let renders = Arc::new(AtomicUsize::new(0));
        let calls = renders.clone();
        let policy = policy(BUDGET).with_failure_renderer(move |failure, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            let status = match failure {
                HttpFailure::Cancelled => StatusCode::TOO_MANY_REQUESTS,
                _ => failure.status(),
            };
            (status, failure.code()).into_response()
        });
        let handler = get(move |admitted: AdmittedRequest| async move {
            let responder = admitted.interruption_responder();
            let receipt = receipt(responder);
            let metadata = if cloned {
                receipt.extensions().clone()
            } else {
                receipt.into_parts().0.extensions
            };
            elapse_in_poll(BUDGET);
            (metadata, responder.render(Interruption::Cancelled)).into_response()
        });
        let client = HttpBoundary::new(policy)
            .assemble(GuardedRouter::new().route("/work", handler))
            .await
            .unwrap()
            .in_process();
        let response = client
            .request(request("GET", "/work"))
            .with_subscriber(capture.dispatch.clone())
            .await;

        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "cloned={cloned}"
        );
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert_eq!(
            to_bytes(response.into_body(), 128).await.unwrap(),
            "operation_cancelled"
        );
        let text = capture.text();
        assert!(
            text.lines()
                .any(|line| line.contains("operation boundary finished")
                    && line.contains("outcome=\"cancelled\"")),
            "{text}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_forwarded_request_shares_completion_across_admission_layers() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        RemoveResponder,
        CloneResponder,
        CloneExtensions,
    }
    use Change::*;

    for change in [RemoveResponder, CloneResponder, CloneExtensions] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let inner = Router::new().route(
            "/work",
            get(
                move |Extension(responder): Extension<RequestInterruptionResponder>| async move {
                    responder.observe_admission_response(move |answer| {
                        tx.send(answer.status()).unwrap()
                    });
                    elapse_in_poll(BUDGET);
                    receipt(&responder)
                },
            ),
        );
        let inner = Boundary::Admission.apply(inner, policy(BUDGET * 2));
        let app = inner.layer(middleware::from_fn(
            move |mut req: Request, next: Next| async move {
                match change {
                    RemoveResponder | CloneResponder => {
                        let responder = req
                            .extensions_mut()
                            .remove::<RequestInterruptionResponder>()
                            .unwrap();
                        if matches!(change, CloneResponder) {
                            req.extensions_mut().insert(responder.clone());
                        }
                    }
                    CloneExtensions => {
                        let mut copy = request("GET", "/work");
                        *copy.extensions_mut() = req.extensions().clone();
                        req = copy;
                    }
                }
                let mut response = next.run(req).await;
                *response.status_mut() = StatusCode::ACCEPTED;
                response
            },
        ));
        let response = Boundary::Admission
            .apply(app, policy(BUDGET))
            .oneshot(request("GET", "/work"))
            .await
            .unwrap();
        let (client, observer) = match change {
            RemoveResponder | CloneResponder => (StatusCode::ACCEPTED, StatusCode::ACCEPTED),
            CloneExtensions => (StatusCode::SERVICE_UNAVAILABLE, StatusCode::CREATED),
        };
        assert_eq!(response.status(), client, "{change:?}");
        assert_eq!(rx.try_recv().unwrap(), observer, "{change:?}");
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_acknowledged_response_can_bypass_the_outer_deadline() {
    #[derive(Clone, Copy, Debug)]
    enum Replacement {
        CopiedExtensions,
        PolicyFailure,
        ExplicitInterruption,
    }
    use Replacement::*;

    for replacement in [CopiedExtensions, PolicyFailure, ExplicitInterruption] {
        let saved = Arc::new(Mutex::new(Extensions::new()));
        let recycled = saved.clone();
        let inner = policy(BUDGET).with_failure_renderer(move |reason, _| {
            let expected = match replacement {
                ExplicitInterruption => HttpFailure::Cancelled,
                _ => HttpFailure::DeadlineExceeded,
            };
            assert_eq!(reason, expected);
            let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
            *response.extensions_mut() = std::mem::take(&mut *recycled.lock().unwrap());
            response
        });
        let handler = get(move |admitted: AdmittedRequest| async move {
            let responder = admitted.interruption_responder();
            elapse_in_poll(BUDGET);
            match replacement {
                CopiedExtensions => {
                    let mut other = StatusCode::OK.into_response();
                    *other.extensions_mut() = receipt(responder).extensions().clone();
                    other
                }
                PolicyFailure => {
                    let (parts, _) = receipt(responder).into_parts();
                    *saved.lock().unwrap() = parts.extensions;
                    StatusCode::OK.into_response()
                }
                ExplicitInterruption => {
                    let mut response = responder.render(Interruption::Cancelled);
                    responder.acknowledge_response(&mut response);
                    response
                }
            }
        });
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(GuardedRouter::new().route(
                "/work",
                handler.layer(middleware::from_fn_with_state(
                    inner,
                    batter_axum::low_level::request_admission,
                )),
            ))
            .await
            .unwrap()
            .in_process();
        let response = client.request(request("GET", "/work")).await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{replacement:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn merging_metadata_cannot_restore_a_receipt_consumed_by_inner_admission() {
    for (explicit, body_only) in [(true, true), (true, false), (false, true), (false, false)] {
        let saved = Arc::new(Mutex::new(None::<Response>));
        let recycled = saved.clone();
        let inner = policy(BUDGET).with_failure_renderer(move |reason, _| {
            let mut response = if explicit {
                assert_eq!(reason, HttpFailure::Cancelled);
                reason.into_response()
            } else {
                assert_eq!(reason, HttpFailure::DeadlineExceeded);
                recycled.lock().unwrap().take().unwrap()
            };
            *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
            response
        });
        let handler = get(move |admitted: AdmittedRequest| async move {
            let responder = admitted.interruption_responder();
            elapse_in_poll(BUDGET);
            if explicit {
                let mut response = responder.render(Interruption::Cancelled);
                if body_only {
                    *response.body_mut() = receipt(responder).into_body();
                } else {
                    responder.acknowledge_response(&mut response);
                }
                response
            } else {
                let mut response = receipt(responder);
                if body_only {
                    response.extensions_mut().clear();
                }
                *saved.lock().unwrap() = Some(response);
                StatusCode::OK.into_response()
            }
        });
        let overlay = middleware::from_fn(|req: Request, next: Next| async move {
            let responder = req
                .extensions()
                .get::<RequestInterruptionResponder>()
                .unwrap();
            let metadata = receipt(responder).extensions().clone();
            let response = next.run(req).await;
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            (metadata, response).into_response()
        });
        let client = HttpBoundary::new(policy(BUDGET))
            .assemble(
                GuardedRouter::new().route(
                    "/work",
                    handler
                        .layer(middleware::from_fn_with_state(
                            inner,
                            batter_axum::low_level::request_admission,
                        ))
                        .layer(overlay),
                ),
            )
            .await
            .unwrap()
            .in_process();
        let response = client.request(request("GET", "/work")).await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "explicit={explicit} body_only={body_only}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_panicking_replacement_body_probe_still_reports_the_timeout() {
    struct Replacement(Body);
    impl HttpBody for Replacement {
        type Data = Bytes;
        type Error = axum::Error;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            panic!("discarded body was polled")
        }

        fn is_end_stream(&self) -> bool {
            // A delegated query may already have reported a matching receipt.
            let _ = self.0.is_end_stream();
            panic!("end query failed")
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handler = get(move |admitted: AdmittedRequest| async move {
        let responder = admitted.interruption_responder();
        responder.observe_admission_response(move |answer| tx.send(answer.status()).unwrap());
        let response = receipt(responder).map(|body| Body::new(Replacement(body)));
        elapse_in_poll(BUDGET);
        response
    });
    let client = HttpBoundary::new(policy(BUDGET))
        .assemble(GuardedRouter::new().route("/work", handler))
        .await
        .unwrap()
        .in_process();
    let response = client.request(request("GET", "/work")).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rx.try_recv().unwrap(), response.status());
}

#[tokio::test(start_paused = true)]
async fn replacing_an_observer_with_a_panicking_capture_preserves_the_receipt() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("discarded observer");
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handler = get(move |admitted: AdmittedRequest| async move {
        let responder = admitted.interruption_responder();
        let receipt = receipt(responder);
        let capture = PanicOnDrop;
        responder.observe_admission_response(move |_| drop(capture));
        responder.observe_admission_response(move |answer| tx.send(answer.status()).unwrap());
        elapse_in_poll(BUDGET);
        receipt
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
                responder.observe_admission_response(move |_| {
                    tracing::info!("observer notified");
                    drop(guard);
                });
            });
            match finish {
                Finish::Notify => {}
                Finish::Replace => responder.observe_admission_response(|_| {}),
                Finish::Abandon => std::future::pending().await,
            }
            receipt(responder)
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
