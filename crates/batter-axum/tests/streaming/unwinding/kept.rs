use super::*;

const UNRETURNED_DESTROYED: &str = "unreturned answer destroyed";

struct TrailerValue;

impl AsRef<[u8]> for TrailerValue {
    fn as_ref(&self) -> &[u8] {
        b"done"
    }
}

impl Drop for TrailerValue {
    fn drop(&mut self) {
        tracing::info!("{UNRETURNED_DESTROYED}");
    }
}

#[derive(Debug)]
struct MarkedError;

impl std::fmt::Display for MarkedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("source failed")
    }
}

impl std::error::Error for MarkedError {}

impl Drop for MarkedError {
    fn drop(&mut self) {
        tracing::info!("{UNRETURNED_DESTROYED}");
    }
}

struct EndsAtOnce {
    with_trailers: bool,
    _destroyed: Marker,
    _panics: PanicsWhenDestroyed,
}

impl HttpBody for EndsAtOnce {
    type Data = Bytes;
    type Error = MarkedError;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, MarkedError>>> {
        if !self.with_trailers {
            return Poll::Ready(Some(Err(MarkedError)));
        }
        let value = HeaderValue::from_maybe_shared(Bytes::from_owner(TrailerValue)).unwrap();
        Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::from_iter([(
            HeaderName::from_static("x-digest"),
            value,
        )])))))
    }
}

#[test]
fn an_answer_a_panicking_source_destructor_kept_back_is_destroyed_inside_the_request_span() {
    for with_trailers in [true, false] {
        let capture = Capture::new();
        let (unwound, at_end, later, exhausted) = paused(&capture, async {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), move |_scope| {
                            Body::new(EndsAtOnce {
                                with_trailers,
                                _destroyed: Marker,
                                _panics: PanicsWhenDestroyed,
                            })
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            let unwound = poll_fn(|cx| {
                let body = Pin::new(response.body_mut());
                Poll::Ready(catch_unwind(AssertUnwindSafe(|| body.poll_frame(cx))).is_err())
            })
            .await;
            let at_end = response.body().is_end_stream();
            let mut poll = async || {
                poll_fn(|cx| Pin::new(response.body_mut()).poll_frame(cx))
                    .await
                    .map(|frame| {
                        frame
                            .map(|_| ())
                            .map_err(|error| std::error::Error::source(&error).unwrap().to_string())
                    })
            };
            let later = (poll().await, poll().await);
            let exhausted = (
                response.body().is_end_stream(),
                response.body().size_hint().exact(),
            );
            (unwound, at_end, later, exhausted)
        });
        assert!(unwound, "trailers: {with_trailers}");
        let text = capture.text();
        let kept_back = text
            .lines()
            .find(|line| line.contains(UNRETURNED_DESTROYED))
            .unwrap_or_else(|| panic!("trailers: {with_trailers}: {text}"));
        assert!(kept_back.contains("batter.http{"), "{text}");
        assert!(!at_end, "trailers: {with_trailers}");
        assert_eq!(
            later,
            (Some(Err("response body ended: panicked".to_owned())), None),
            "trailers: {with_trailers}"
        );
        assert_eq!(exhausted, (true, Some(0)), "trailers: {with_trailers}");
        let outcome = if with_trailers { "completed" } else { "failed" };
        let level = if with_trailers { "INFO" } else { "WARN" };
        assert_finished(&capture, level, outcome);
    }
}

struct TrailerValuePanics;

impl AsRef<[u8]> for TrailerValuePanics {
    fn as_ref(&self) -> &[u8] {
        b"done"
    }
}

impl Drop for TrailerValuePanics {
    fn drop(&mut self) {
        panic!("trailer value destroyed");
    }
}

struct BothPanic {
    blocks: std::time::Duration,
    _destroyed: Marker,
    _panics: PanicsWhenDestroyed,
}

impl HttpBody for BothPanic {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        std::thread::sleep(self.blocks);
        let mut trailers = HeaderMap::new();
        for _ in 0..2 {
            let value =
                HeaderValue::from_maybe_shared(Bytes::from_owner(TrailerValuePanics)).unwrap();
            trailers.append("x-digest", value);
        }
        Poll::Ready(Some(Ok(Frame::trailers(trailers))))
    }
}

#[test]
fn a_kept_answer_whose_destructor_panics_after_the_sources_does_not_abort() {
    let capture = Capture::new();
    let (unwound, next) = paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), |_scope| {
                        Body::new(BothPanic {
                            blocks: std::time::Duration::ZERO,
                            _destroyed: Marker,
                            _panics: PanicsWhenDestroyed,
                        })
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        let unwound = poll_fn(|cx| {
            let body = Pin::new(response.body_mut());
            Poll::Ready(catch_unwind(AssertUnwindSafe(|| body.poll_frame(cx))).is_err())
        })
        .await;
        let next = poll_fn(|cx| Pin::new(response.body_mut()).poll_frame(cx))
            .await
            .map(|frame| {
                frame
                    .map(|_| ())
                    .map_err(|error| std::error::Error::source(&error).unwrap().to_string())
            });
        (unwound, next)
    });
    assert!(unwound);
    assert_eq!(next, Some(Err("response body ended: panicked".to_owned())));
    assert_finished(&capture, "INFO", "completed");
    let text = capture.text();
    assert!(text.contains(DESTROYED), "{text}");
}

#[test]
fn a_rejected_answer_whose_destructor_panics_after_the_sources_does_not_abort() {
    let capture = Capture::new();
    let (unwound, next) = capture.block_on(async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    let budget = batter_axum::BodyBudget::new(
                        std::time::Duration::from_secs(60),
                        std::time::Duration::from_millis(50),
                    )
                    .unwrap();
                    admitted.into_streaming_response(budget, |_scope| {
                        Body::new(BothPanic {
                            blocks: std::time::Duration::from_millis(250),
                            _destroyed: Marker,
                            _panics: PanicsWhenDestroyed,
                        })
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        let unwound = poll_fn(|cx| {
            let body = Pin::new(response.body_mut());
            Poll::Ready(catch_unwind(AssertUnwindSafe(|| body.poll_frame(cx))).is_err())
        })
        .await;
        let next = poll_fn(|cx| Pin::new(response.body_mut()).poll_frame(cx))
            .await
            .map(|frame| {
                frame
                    .map(|_| ())
                    .map_err(|error| std::error::Error::source(&error).unwrap().to_string())
            });
        (unwound, next)
    });
    assert!(unwound);
    assert_eq!(next, Some(Err("response body ended: panicked".to_owned())));
    assert_finished(&capture, "WARN", "idle_timeout");
    let text = capture.text();
    assert!(text.contains(DESTROYED), "{text}");
}

const PAYLOAD_DESTROYED: &str = "superseded panic payload destroyed";

struct MarkedPayload;

impl Drop for MarkedPayload {
    fn drop(&mut self) {
        tracing::info!("{PAYLOAD_DESTROYED}");
    }
}

struct PanicsWithAPayload;

impl Drop for PanicsWithAPayload {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            std::panic::panic_any(MarkedPayload);
        }
    }
}

struct BothPanicWithPayloads {
    _panics: PanicsWithAPayload,
}

impl HttpBody for BothPanicWithPayloads {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let value = HeaderValue::from_maybe_shared(Bytes::from_owner(TrailerValuePanics)).unwrap();
        Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::from_iter([(
            HeaderName::from_static("x-digest"),
            value,
        )])))))
    }
}

#[test]
fn a_superseded_panic_payload_is_destroyed_under_the_hand_over_dispatcher() {
    let requests = Capture::new();
    let handed_over = Capture::new();
    let unwound = paused(&requests, async {
        let handle = ready();
        let under = handed_over.dispatch.clone();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move {
                    tracing::dispatcher::with_default(&under, || {
                        admitted.into_streaming_response(budget(60, 5), |_scope| {
                            Body::new(BothPanicWithPayloads {
                                _panics: PanicsWithAPayload,
                            })
                        })
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        poll_fn(|cx| {
            let body = Pin::new(response.body_mut());
            Poll::Ready(catch_unwind(AssertUnwindSafe(|| body.poll_frame(cx))).is_err())
        })
        .await
    });
    assert!(unwound);
    let text = handed_over.text();
    assert!(text.contains(PAYLOAD_DESTROYED), "{text}");
    let elsewhere = requests.text();
    assert!(!elsewhere.contains(PAYLOAD_DESTROYED), "{elsewhere}");
}

struct PanickingSecondaryPayload;
struct LeakedReplacement;

impl Drop for PanickingSecondaryPayload {
    fn drop(&mut self) {
        tracing::info!("{PAYLOAD_DESTROYED}");
        std::panic::panic_any(LeakedReplacement);
    }
}

impl Drop for LeakedReplacement {
    fn drop(&mut self) {
        panic!("opaque replacement payload must not be dropped");
    }
}

struct PendingSourcePanicsOnDrop {
    panicking_payload: bool,
    _destroyed: Marker,
}

impl Drop for PendingSourcePanicsOnDrop {
    fn drop(&mut self) {
        if self.panicking_payload {
            std::panic::panic_any(PanickingSecondaryPayload);
        } else {
            std::panic::panic_any(MarkedPayload);
        }
    }
}

impl HttpBody for PendingSourcePanicsOnDrop {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Pending
    }
}

#[test]
fn a_handler_unwind_disposes_a_panicking_sources_payload_under_the_hand_over_dispatcher() {
    for panicking_payload in [false, true] {
        let requests = Capture::new();
        let handed_over = Capture::new();
        let escaped = Escaped::default();
        let kept = escaped.clone();
        let under = handed_over.dispatch.clone();
        let panic_message = paused(&requests, async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        let response = tracing::dispatcher::with_default(&under, || {
                            admitted.into_streaming_response(budget(60, 5), |scope| {
                                kept.keep(scope.context());
                                Body::new(PendingSourcePanicsOnDrop {
                                    panicking_payload,
                                    _destroyed: Marker,
                                })
                            })
                        });
                        if std::hint::black_box(true) {
                            panic!("handler failed after the hand-over");
                        }
                        response
                    }),
                ),
            )
            .await;
            let request = tokio::spawn(async move { get(&app, "/").await });
            let err = request.await.unwrap_err();
            assert!(err.is_panic(), "panicking_payload={panicking_payload}");
            err.into_panic()
                .downcast_ref::<&str>()
                .copied()
                .unwrap_or_default()
                .to_owned()
        });
        assert_eq!(
            panic_message, "handler failed after the hand-over",
            "panicking_payload={panicking_payload}"
        );
        assert_eq!(
            escaped.context().check(),
            Err(Interruption::Cancelled),
            "panicking_payload={panicking_payload}"
        );
        let event = assert_finished(&requests, "WARN", "panicked");
        assert!(!event.contains("handler failed"), "{event}");
        let hand_over_text = handed_over.text();
        assert!(
            hand_over_text.contains(DESTROYED),
            "panicking_payload={panicking_payload}: {hand_over_text}"
        );
        assert!(
            hand_over_text.contains(PAYLOAD_DESTROYED),
            "panicking_payload={panicking_payload}: {hand_over_text}"
        );
        let request_text = requests.text();
        assert!(
            !request_text.contains(DESTROYED),
            "panicking_payload={panicking_payload}: {request_text}"
        );
        assert!(
            !request_text.contains(PAYLOAD_DESTROYED),
            "panicking_payload={panicking_payload}: {request_text}"
        );
    }
}

#[test]
fn the_completion_event_counts_final_data_accepted_before_teardown_unwinds() {
    struct LastData {
        sent: bool,
        _cleanup: PanicsWhenDestroyed,
    }

    impl HttpBody for LastData {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            if std::mem::replace(&mut self.sent, true) {
                return Poll::Ready(None);
            }
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"final")))))
        }
        fn is_end_stream(&self) -> bool {
            self.sent
        }
    }
    let capture = Capture::new();
    paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), |_| {
                        Body::new(LastData {
                            sent: false,
                            _cleanup: PanicsWhenDestroyed,
                        })
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        let mut body = Pin::new(response.body_mut());
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(catch_unwind(AssertUnwindSafe(|| body.as_mut().poll_frame(&mut cx))).is_err());
        let event = assert_finished(&capture, "INFO", "completed");
        assert!(event.contains("bytes=5"), "{event}");
        let Poll::Ready(Some(Err(error))) = body.as_mut().poll_frame(&mut cx) else {
            panic!("expected the interruption")
        };
        assert_eq!(error.to_string(), "response body ended: panicked");
        assert!(matches!(
            body.as_mut().poll_frame(&mut cx),
            Poll::Ready(None)
        ));
    });
}
