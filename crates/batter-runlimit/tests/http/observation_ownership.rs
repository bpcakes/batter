use super::*;

#[derive(Clone, Copy)]
enum PanicStage {
    NativeCheck,
    Handler,
}

async fn panic_retains_observation(stage: PanicStage) {
    let running = running().await;
    let capture = Capture::new("info");
    let backend = Backend::new(match stage {
        PanicStage::NativeCheck => Mode::Panic,
        PanicStage::Handler => Mode::Return(allowed()),
    });
    let handlers = Arc::new(AtomicUsize::new(0));
    let entered = handlers.clone();
    let client = prepare(
        Quota::new(backend.clone()),
        vec![policy("owner", 1)],
        request_policy(&running, 1000),
        Router::new().route(
            "/work",
            post(move |_body: Bytes| async move {
                entered.fetch_add(1, Ordering::SeqCst);
                panic!("secret handler panic");
                #[expect(unreachable_code, reason = "names the handler response type")]
                StatusCode::OK
            }),
        ),
    )
    .in_process();
    let polls = Arc::new(AtomicUsize::new(0));
    let mut request = request("/work", "Bearer secret-a");
    *request.body_mut() = Body::new(CountBody {
        polls: polls.clone(),
        bytes: Some(Bytes::from_static(b"body")),
    });
    let dispatch = capture.dispatch.clone();
    let result = tokio::spawn(async move {
        client
            .request(request, peer())
            .with_subscriber(dispatch)
            .await
    })
    .await;
    assert!(result.unwrap_err().is_panic());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.dropped.load(Ordering::SeqCst), 1);
    let events = capture.events();
    assert_eq!(events.len(), 1, "{}", capture.text());
    assert!(events[0].contains("http_outcome=\"dropped\""));
    match stage {
        PanicStage::NativeCheck => {
            assert_eq!(handlers.load(Ordering::SeqCst), 0);
            assert_eq!(polls.load(Ordering::SeqCst), 0);
            assert!(events[0].contains("quota_outcome=\"unresolved\""));
            assert!(events[0].contains("quota_consumption=\"unknown\""));
        }
        PanicStage::Handler => {
            assert_eq!(handlers.load(Ordering::SeqCst), 1);
            assert!(polls.load(Ordering::SeqCst) > 0);
            assert!(events[0].contains("quota_outcome=\"allowed\""));
            assert!(events[0].contains("quota_consumption=\"consumed\""));
        }
    }
    assert!(!capture.text().contains("secret"));
    finish(running).await;
}

#[tokio::test]
async fn native_panic_retains_unknown_consumption_without_body_or_handler() {
    panic_retains_observation(PanicStage::NativeCheck).await;
}

#[tokio::test]
async fn handler_panic_preserves_the_already_published_grant() {
    panic_retains_observation(PanicStage::Handler).await;
}

#[tokio::test]
async fn authentication_failure_leaves_observation_unstarted_and_body_unpolled() {
    let running = running().await;
    let capture = Capture::new("info");
    let backend = Backend::new(Mode::Return(allowed()));
    let handlers = Arc::new(AtomicUsize::new(0));
    let entered = handlers.clone();
    let client = prepare(
        Quota::new(backend.clone()),
        vec![policy("owner", 1)],
        request_policy(&running, 1000),
        Router::new().route(
            "/work",
            post(move |_body: Bytes| async move {
                entered.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }),
        ),
    )
    .in_process();
    let polls = Arc::new(AtomicUsize::new(0));
    let mut request = request("/work", "invalid");
    *request.body_mut() = Body::new(CountBody {
        polls: polls.clone(),
        bytes: Some(Bytes::from_static(b"body")),
    });
    let response = capture.run(client.request(request, peer())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert_eq!(handlers.load(Ordering::SeqCst), 0);
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    let events = capture.events();
    assert_eq!(events.len(), 1);
    assert!(events[0].contains("quota_outcome=\"not_checked\""));
    assert!(events[0].contains("quota_consumption=\"not_consumed\""));
    finish(running).await;
}

fn elapse_in_poll(time: Duration) {
    // Awaiting advance would yield to the deadline timer before the handler returns.
    let start = tokio::time::Instant::now();
    let mut tick = std::pin::pin!(tokio::time::advance(time));
    let _ = tick
        .as_mut()
        .poll(&mut Context::from_waker(std::task::Waker::noop()));
    assert_eq!(start.elapsed(), time);
}

#[derive(Clone, Copy)]
enum LateHandlerReply {
    RenderedInterruption,
    OrdinaryOk,
}

async fn assert_http_quota_late_completion(reply: LateHandlerReply) {
    use axum::{http::HeaderValue, response::IntoResponse};
    use batter_axum::{AdmittedRequest, HttpFailure, RequestPolicy, ResponseConstructionBudget};
    use batter_core::{lifecycle::ShutdownHandle, operation::Interruption};

    let capture = Capture::new("info");
    let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let renders = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&renders);
    let policy_cfg = RequestPolicy::new(
        control.operation_admission(),
        ResponseConstructionBudget::new(Duration::from_millis(10)).unwrap(),
    )
    .with_failure_renderer(move |reason, _| {
        assert_eq!(reason, HttpFailure::DeadlineExceeded);
        calls.fetch_add(1, Ordering::SeqCst);
        (StatusCode::SERVICE_UNAVAILABLE, "expired").into_response()
    });
    let client = prepare(
        Quota::new(memory()),
        vec![policy("owner", 1)],
        policy_cfg,
        Router::new().route(
            "/work",
            post(move |admitted: AdmittedRequest| async move {
                assert!(admitted.context().check().is_ok());
                elapse_in_poll(Duration::from_millis(11));
                assert_eq!(
                    admitted.context().check(),
                    Err(Interruption::DeadlineExceeded)
                );
                match reply {
                    LateHandlerReply::RenderedInterruption => {
                        let mut response = admitted
                            .interruption_responder()
                            .render(Interruption::DeadlineExceeded);
                        response
                            .headers_mut()
                            .insert("x-handler-meta", HeaderValue::from_static("preserved"));
                        response
                    }
                    LateHandlerReply::OrdinaryOk => "ok".into_response(),
                }
            }),
        ),
    )
    .in_process();

    let response = capture
        .run(client.request(request("/work", "Bearer secret-a"), peer()))
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(renders.load(Ordering::SeqCst), 1);
    if matches!(reply, LateHandlerReply::RenderedInterruption) {
        assert_eq!(response.headers()["x-handler-meta"], "preserved");
    }
    assert_eq!(
        &to_bytes(response.into_body(), 128).await.unwrap()[..],
        b"expired"
    );

    let text = capture.text();
    let http_ops: Vec<_> = text
        .lines()
        .filter(|line| {
            line.contains("operation boundary finished")
                && line.contains("operation=\"http.response_construction\"")
                && !line.contains("operation=\"quota.")
        })
        .collect();
    assert_eq!(http_ops.len(), 1, "{text}");
    assert!(
        http_ops[0].contains("outcome=\"deadline_exceeded\""),
        "{text}"
    );
    let events = capture.events();
    assert_eq!(events.len(), 1, "{text}");
    assert!(events[0].contains("status=503"), "{text}");
    assert!(events[0].contains("quota_outcome=\"allowed\""), "{text}");
    assert!(
        events[0].contains("quota_consumption=\"consumed\""),
        "{text}"
    );

    let second = client
        .request(request("/work", "Bearer secret-a"), peer())
        .await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(start_paused = true)]
async fn http_quota_preserves_handler_rendered_interruption_on_late_final_poll() {
    assert_http_quota_late_completion(LateHandlerReply::RenderedInterruption).await;
}

#[tokio::test(start_paused = true)]
async fn http_quota_replaces_late_ordinary_response_once_and_keeps_grant_consumed() {
    assert_http_quota_late_completion(LateHandlerReply::OrdinaryOk).await;
}
