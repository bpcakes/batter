use super::{capture::Capture, support::request};
use axum::{body::to_bytes, http::StatusCode, response::IntoResponse, routing::get};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, HttpFailure, RequestPolicy,
    ResponseConstructionBudget,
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
use tokio::time::{Instant, advance};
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
        let (handle, approval) = ShutdownHandle::new_with_readiness_approval();
        let saved = Arc::new(std::sync::OnceLock::<axum::http::Extensions>::new());
        let inner = RequestPolicy::new(
            handle.operation_admission(),
            ResponseConstructionBudget::new(BUDGET * 2).unwrap(),
        );
        approval.approve();
        let policy = RequestPolicy::new(
            handle.operation_admission(),
            ResponseConstructionBudget::new(BUDGET).unwrap(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = HttpBoundary::new(policy)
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
                    .layer(axum::middleware::from_fn_with_state(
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
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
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
