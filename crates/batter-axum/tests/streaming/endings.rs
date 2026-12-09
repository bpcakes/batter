use super::support::{
    Escaped, assert_finished, budget, client, finished, get, next, paused, ready,
};
use crate::capture::Capture;
use axum::{
    body::{Body, Bytes, HttpBody},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    routing::get as route,
};
use batter_axum::{AdmittedRequest, BodyBudget, GuardedRouter};
use batter_core::operation::Interruption;
use http_body::{Frame, SizeHint};
use std::{
    convert::Infallible,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

const POLLED_AFTER_TRAILERS: &str = "source polled after its trailers";
const END_ASKED_AFTER_SLOW_FRAME: &str = "end asked after the slow frame's destruction";

struct Trailed {
    frames: u8,
    promised: Option<u64>,
}

impl HttpBody for Trailed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.frames += 1;
        match self.frames {
            1 => Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"hello"))))),
            2 => Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::from_iter([(
                HeaderName::from_static("x-digest"),
                HeaderValue::from_static("done"),
            )]))))),
            _ => {
                tracing::info!("{POLLED_AFTER_TRAILERS}");
                Poll::Pending
            }
        }
    }

    fn size_hint(&self) -> SizeHint {
        self.promised.map(SizeHint::with_exact).unwrap_or_default()
    }
}

struct AroundTrailers {
    trailers: Option<HeaderMap>,
    with_trailers: (Result<(), Interruption>, usize),
    ended_at_once: bool,
    reported_end: bool,
    ended_later: bool,
}

fn polled_past_trailers(capture: &Capture, promised: Option<u64>) -> AroundTrailers {
    let escaped = Escaped::default();
    paused(capture, async move {
        let handle = ready();
        let kept = escaped.clone();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), move |scope| {
                        kept.keep(scope.context());
                        Body::new(Trailed {
                            frames: 0,
                            promised,
                        })
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        let body = response.body_mut();
        let mut poll =
            async || poll_fn(|cx| Poll::Ready(Pin::new(&mut *body).poll_frame(cx))).await;
        assert!(matches!(poll().await, Poll::Ready(Some(Ok(frame))) if frame.is_data()));
        assert!(escaped.context().check().is_ok());
        assert!(finished(capture).is_empty(), "{}", capture.text());
        let trailers = match poll().await {
            Poll::Ready(Some(Ok(frame))) => frame.into_trailers().ok(),
            _ => None,
        };
        let with_trailers = (escaped.context().check(), finished(capture).len());
        let ended_at_once = matches!(poll().await, Poll::Ready(None));
        let reported_end = response.body().is_end_stream();
        tokio::time::advance(Duration::from_secs(6)).await;
        AroundTrailers {
            trailers,
            with_trailers,
            ended_at_once,
            reported_end,
            ended_later: next(response.body_mut()).await.is_none(),
        }
    })
}

fn assert_ended_with_trailers(capture: &Capture, seen: AroundTrailers) {
    assert_eq!(seen.trailers.unwrap()["x-digest"], "done");
    assert_eq!(seen.with_trailers, (Err(Interruption::Cancelled), 1));
    assert!(seen.ended_at_once);
    assert!(seen.reported_end);
    assert!(seen.ended_later);
    let text = capture.text();
    assert!(!text.contains(POLLED_AFTER_TRAILERS), "{text}");
}

#[test]
fn trailers_end_the_body_for_a_holder_that_polls_on() {
    let capture = Capture::new();
    let seen = polled_past_trailers(&capture, Some(5));
    assert_ended_with_trailers(&capture, seen);
    let event = assert_finished(&capture, "INFO", "completed");
    assert!(event.contains("bytes=5"), "{event}");
}

#[test]
fn trailers_short_of_the_declared_size_end_the_body_as_failed() {
    let capture = Capture::new();
    let seen = polled_past_trailers(&capture, Some(10));
    assert_ended_with_trailers(&capture, seen);
    let event = assert_finished(&capture, "WARN", "failed");
    assert!(event.contains("bytes=5"), "{event}");
}

#[derive(Clone, Copy, Debug)]
enum Slow {
    EndQuery,
    FrameDestructor,
}

struct EmptyBuffer(Duration);

impl AsRef<[u8]> for EmptyBuffer {
    fn as_ref(&self) -> &[u8] {
        &[]
    }
}

impl Drop for EmptyBuffer {
    fn drop(&mut self) {
        std::thread::sleep(self.0);
    }
}

struct EndsWithSlowEmpty {
    polls: u8,
    slow: Slow,
    blocks: Duration,
}

impl HttpBody for EndsWithSlowEmpty {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.polls += 1;
        let destroying = match self.slow {
            Slow::FrameDestructor => self.blocks,
            Slow::EndQuery => Duration::ZERO,
        };
        match self.polls {
            1 => Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"hello"))))),
            2 => Poll::Ready(Some(Ok(Frame::data(Bytes::from_owner(EmptyBuffer(
                destroying,
            )))))),
            _ => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        if self.polls == 2 {
            match self.slow {
                Slow::EndQuery => std::thread::sleep(self.blocks),
                Slow::FrameDestructor => tracing::info!("{END_ASKED_AFTER_SLOW_FRAME}"),
            }
        }
        self.polls >= 2
    }
}

#[test]
fn a_final_empty_frame_answered_after_a_bound_is_not_a_clean_end() {
    let blocks = Duration::from_millis(400);
    let cases = [(60_000, "idle_timeout"), (200, "deadline_exceeded")];
    for ((total, outcome), slow) in cases
        .into_iter()
        .flat_map(|case| [(case, Slow::EndQuery), (case, Slow::FrameDestructor)])
    {
        let capture = Capture::new();
        let (first, second) = capture.block_on(async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        let budget = BodyBudget::new(
                            Duration::from_millis(total),
                            Duration::from_millis(150),
                        )
                        .unwrap();
                        admitted.into_streaming_response(budget, move |_scope| {
                            Body::new(EndsWithSlowEmpty {
                                polls: 0,
                                slow,
                                blocks,
                            })
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            let first = next(response.body_mut()).await;
            (first, next(response.body_mut()).await)
        });
        assert_eq!(first.unwrap().unwrap(), "hello", "{outcome} {slow:?}");
        let error = second
            .unwrap_or_else(|| panic!("a clean end for {outcome} {slow:?}"))
            .unwrap_err();
        assert_eq!(
            std::error::Error::source(&error).unwrap().to_string(),
            format!("response body ended: {outcome}"),
            "{slow:?}"
        );
        let event = assert_finished(&capture, "WARN", outcome);
        assert!(event.contains("bytes=5"), "{event}");
        let text = capture.text();
        assert!(
            !text.contains(END_ASKED_AFTER_SLOW_FRAME),
            "{slow:?}: {text}"
        );
    }
}

#[test]
fn a_start_refused_after_the_response_reports_to_the_requests_subscriber() {
    let capture = Capture::new();
    let other = Capture::new();
    let kept: Arc<Mutex<Option<AdmittedRequest>>> = Arc::default();
    paused(&capture, {
        let kept = kept.clone();
        async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        *kept.lock().unwrap() = Some(admitted);
                        "kept"
                    }),
                ),
            )
            .await;
            assert_eq!(get(&app, "/").await.status(), StatusCode::OK);
        }
    });
    assert!(finished(&capture).is_empty(), "{}", capture.text());
    let stale = kept.lock().unwrap().take().unwrap();
    let request_id = stale.correlation_id().as_str().to_owned();
    tracing::dispatcher::with_default(&capture.dispatch, || {
        let unrelated = tracing::info_span!("unrelated");
        let _entered = unrelated.enter();
        tracing::dispatcher::with_default(&other.dispatch, || {
            drop(stale.into_streaming_response(budget(60, 5), |_scope| Body::empty()));
        });
    });
    let event = assert_finished(&capture, "WARN", "cancelled");
    assert!(
        event.contains(&format!("request_id=\"{request_id}\"")),
        "{event}"
    );
    assert!(!event.contains("batter.http{"), "{event}");
    assert!(!event.contains("unrelated"), "{event}");
    let elsewhere = other.text();
    assert!(elsewhere.is_empty(), "{elsewhere}");
}

#[test]
fn a_body_kept_while_another_response_is_returned_is_not_judged_by_that_response() {
    let capture = Capture::new();
    let kept: Arc<Mutex<Option<Body>>> = Arc::default();
    let events = &capture;
    paused(events, async move {
        let handle = ready();
        let stash = kept.clone();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move {
                    let started = admitted.into_streaming_response(budget(60, 5), |_scope| {
                        Body::from_stream(
                            futures_util::stream::pending::<Result<Bytes, Infallible>>(),
                        )
                    });
                    *stash.lock().unwrap() = Some(started.into_body());
                    StatusCode::OK
                }),
            ),
        )
        .await;
        let response = get(&app, "/").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body().size_hint().exact(), Some(0));
        drop(response);
        assert!(finished(events).is_empty(), "{}", events.text());
        drop(kept.lock().unwrap().take());
    });
    let event = assert_finished(&capture, "INFO", "dropped");
    assert!(event.contains("bytes=0"), "{event}");
}

fn drained_with_late_length(
    capture: &Capture,
    length: &'static str,
    source: fn() -> Body,
) -> (String, Option<String>) {
    paused(capture, async move {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move {
                    let started =
                        admitted.into_streaming_response(budget(60, 5), move |_scope| source());
                    ([(axum::http::header::CONTENT_LENGTH, length)], started)
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        super::support::drain(response.body_mut()).await
    })
}

#[test]
fn a_length_added_after_the_hand_over_is_ignored_in_process_too() {
    let capture = Capture::new();
    let drained = drained_with_late_length(&capture, "10", || {
        Body::from_stream(futures_util::stream::iter([Ok::<_, Infallible>(
            Bytes::from_static(b"hello"),
        )]))
    });
    assert_eq!(drained, ("hello".to_owned(), None));
    let event = assert_finished(&capture, "INFO", "completed");
    assert!(event.contains("bytes=5"), "{event}");
}

#[test]
fn a_collecting_holder_meets_an_outcome_a_transport_that_stops_does_not() {
    let capture = Capture::new();
    let drained = drained_with_late_length(&capture, "5", || {
        let first = futures_util::stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"hello"))]);
        Body::from_stream(futures_util::StreamExt::chain(
            first,
            futures_util::stream::pending(),
        ))
    });
    assert_eq!(
        drained,
        (
            "hello".to_owned(),
            Some("response body ended: idle_timeout".to_owned())
        )
    );
    let event = assert_finished(&capture, "WARN", "idle_timeout");
    assert!(event.contains("bytes=5"), "{event}");
}

#[test]
fn fulfilling_the_declaration_does_not_hide_a_later_source_error() {
    let capture = Capture::new();
    paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), |_| {
                        let frames = [
                            Ok(Bytes::from_static(b"hello")),
                            Err(std::io::Error::other("source failed")),
                        ];
                        (
                            [(axum::http::header::CONTENT_LENGTH, "5")],
                            Body::from_stream(futures_util::stream::iter(frames)),
                        )
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        let body = response.body_mut();
        assert_eq!(next(body).await.unwrap().unwrap(), "hello");
        assert!(!body.is_end_stream());
        assert_eq!(
            next(body).await.unwrap().unwrap_err().to_string(),
            "response body ended: failed"
        );
        assert!(body.is_end_stream());
        assert!(next(body).await.is_none());
    });
    let event = assert_finished(&capture, "WARN", "failed");
    assert!(event.contains("bytes=5"), "{event}");
}

#[test]
fn exceeding_the_declared_length_is_observed_on_source_end_and_on_drop() {
    let sources: [fn() -> Body; 2] = [
        || Body::from("toolong"),
        || Body::from_stream(futures_util::stream::iter([Ok::<_, Infallible>("toolong")])),
    ];
    for source in sources {
        let capture = Capture::new();
        paused(&capture, async {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), |_| {
                            ([(axum::http::header::CONTENT_LENGTH, "5")], source())
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            assert_eq!(next(response.body_mut()).await.unwrap().unwrap(), "toolong");
            drop(response);
        });
        let event = assert_finished(&capture, "WARN", "failed");
        assert!(event.contains("bytes=7"), "{event}");
    }
}
