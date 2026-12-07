use super::support::{
    DESTROYED, Escaped, Marker, assert_finished, budget, client, get, paused, ready,
};
use crate::capture::Capture;
use axum::{
    body::{Body, Bytes, HttpBody},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::IntoResponse,
    routing::get as route,
};
use batter_axum::{AdmittedRequest, GuardedRouter};
use batter_core::operation::Interruption;
use http_body::{Frame, SizeHint};
use std::{
    convert::Infallible,
    future::poll_fn,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

const ENTERED_AFTER_UNWIND: &str = "source entered after its call unwound";

struct PanicsWhenDestroyed;

impl AsRef<[u8]> for PanicsWhenDestroyed {
    fn as_ref(&self) -> &[u8] {
        &[]
    }
}

impl Drop for PanicsWhenDestroyed {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            panic!("empty frame destroyed");
        }
    }
}

struct PanicsThenTrailers {
    polled: bool,
}

impl HttpBody for PanicsThenTrailers {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if std::mem::replace(&mut self.polled, true) {
            tracing::info!("{ENTERED_AFTER_UNWIND}");
            return Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::new()))));
        }
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_owner(
            PanicsWhenDestroyed,
        )))))
    }

    fn is_end_stream(&self) -> bool {
        if self.polled {
            tracing::info!("{ENTERED_AFTER_UNWIND}");
        }
        false
    }

    fn size_hint(&self) -> SizeHint {
        if self.polled {
            tracing::info!("{ENTERED_AFTER_UNWIND}");
        }
        SizeHint::default()
    }
}

struct PanicsWhenPolled {
    polled: bool,
    _cleanup: Option<PanicsWhenDestroyed>,
}

impl HttpBody for PanicsWhenPolled {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if std::mem::replace(&mut self.polled, true) {
            tracing::info!("{ENTERED_AFTER_UNWIND}");
            return Poll::Ready(None);
        }
        panic!("source polled");
    }

    fn is_end_stream(&self) -> bool {
        if self.polled {
            tracing::info!("{ENTERED_AFTER_UNWIND}");
        }
        false
    }

    fn size_hint(&self) -> SizeHint {
        if self.polled {
            tracing::info!("{ENTERED_AFTER_UNWIND}");
        }
        SizeHint::default()
    }
}

#[test]
fn a_body_whose_call_unwound_ends_as_panicked_for_a_holder_that_polls_on() {
    let sources: [fn() -> Body; 3] = [
        || Body::new(PanicsThenTrailers { polled: false }),
        || {
            Body::new(PanicsWhenPolled {
                polled: false,
                _cleanup: None,
            })
        },
        || {
            Body::new(PanicsWhenPolled {
                polled: false,
                _cleanup: Some(PanicsWhenDestroyed),
            })
        },
    ];
    for (case, source) in sources.into_iter().enumerate() {
        let capture = Capture::new();
        let escaped = Escaped::default();
        let (unwound, cancelled_at_once, at_end, sized, second, third) = paused(&capture, async {
            let handle = ready();
            let kept = escaped.clone();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), move |scope| {
                            kept.keep(scope.context());
                            source()
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            assert!(escaped.context().check().is_ok());
            let unwound = poll_fn(|cx| {
                let body = Pin::new(response.body_mut());
                let unwound = catch_unwind(AssertUnwindSafe(|| body.poll_frame(cx))).unwrap_err();
                Poll::Ready(unwound.downcast_ref::<&str>().copied())
            })
            .await;
            let cancelled_at_once = escaped.context().check();
            let at_end = response.body().is_end_stream();
            let sized = response.body().size_hint().exact();
            let mut poll = async || {
                poll_fn(|cx| Pin::new(response.body_mut()).poll_frame(cx))
                    .await
                    .map(|frame| {
                        frame
                            .map(|_| ())
                            .map_err(|error| std::error::Error::source(&error).unwrap().to_string())
                    })
            };
            let second = poll().await;
            let third = poll().await;
            let exhausted = (
                response.body().is_end_stream(),
                response.body().size_hint().exact(),
            );
            (
                unwound,
                cancelled_at_once,
                at_end,
                sized,
                second,
                (third, exhausted),
            )
        });
        assert_eq!(
            unwound,
            Some(if case == 0 {
                "empty frame destroyed"
            } else {
                "source polled"
            }),
            "case {case}"
        );
        assert_eq!(
            cancelled_at_once,
            Err(Interruption::Cancelled),
            "case {case}"
        );
        assert!(!at_end, "case {case}");
        assert_eq!(sized, None, "case {case}");
        assert_eq!(
            second,
            Some(Err("response body ended: panicked".to_owned())),
            "case {case}"
        );
        assert_eq!(third, (None, (true, Some(0))), "case {case}");
        assert_finished(&capture, "WARN", "panicked");
        let text = capture.text();
        assert!(!text.contains(ENTERED_AFTER_UNWIND), "case {case}: {text}");
    }
}

const ASKED: &str = "source asked for its end or size";

struct Watched {
    sent: bool,
    _destroyed: Marker,
}

impl Drop for Watched {
    fn drop(&mut self) {
        panic!("source cleanup failed");
    }
}

impl HttpBody for Watched {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if std::mem::replace(&mut self.sent, true) {
            return Poll::Ready(None);
        }
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"hello")))))
    }

    fn is_end_stream(&self) -> bool {
        tracing::info!("{ASKED}");
        false
    }

    fn size_hint(&self) -> SizeHint {
        tracing::info!("{ASKED}");
        SizeHint::default()
    }
}

struct UnaskableSize;

impl HttpBody for UnaskableSize {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Pending
    }

    fn size_hint(&self) -> SizeHint {
        panic!("size asked");
    }
}

#[test]
fn the_hand_over_asks_no_size_the_declaration_does_not_need() {
    let capture = Capture::new();
    let kept: Arc<Mutex<Vec<Body>>> = Arc::default();
    let events = &capture;
    paused(events, {
        let kept = kept.clone();
        async move {
            let handle = ready();
            let lengthy = kept.clone();
            let contentless = kept.clone();
            let app = client(
                &handle,
                GuardedRouter::new()
                    .route(
                        "/declared",
                        route(move |admitted: AdmittedRequest| async move {
                            let started =
                                admitted.into_streaming_response(budget(60, 5), |_scope| {
                                    ([(header::CONTENT_LENGTH, "5")], Body::new(UnaskableSize))
                                });
                            lengthy.lock().unwrap().push(started.into_body());
                            StatusCode::OK
                        }),
                    )
                    .route(
                        "/contentless",
                        route(move |admitted: AdmittedRequest| async move {
                            let started =
                                admitted.into_streaming_response(budget(60, 5), |_scope| {
                                    (StatusCode::NO_CONTENT, Body::new(UnaskableSize))
                                        .into_response()
                                });
                            contentless.lock().unwrap().push(started.into_body());
                            StatusCode::OK
                        }),
                    ),
            )
            .await;
            assert_eq!(get(&app, "/declared").await.status(), StatusCode::OK);
            assert_eq!(get(&app, "/contentless").await.status(), StatusCode::OK);
        }
    });
    assert_eq!(kept.lock().unwrap().len(), 2);
    let text = capture.text();
    assert!(!text.contains("panicked"), "{text}");
}

#[test]
fn a_body_destroyed_while_its_holder_unwinds_keeps_its_span() {
    let capture = Capture::new();
    paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), |_scope| {
                        Body::new(Watched {
                            sent: false,
                            _destroyed: Marker,
                        })
                    })
                }),
            ),
        )
        .await;
        struct ObserveDrop<'a> {
            response: Option<axum::response::Response>,
            returned: &'a std::cell::Cell<bool>,
        }
        impl Drop for ObserveDrop<'_> {
            fn drop(&mut self) {
                let response = self.response.take();
                self.returned
                    .set(catch_unwind(AssertUnwindSafe(|| drop(response))).is_ok());
            }
        }
        let response = get(&app, "/").await;
        let returned = std::cell::Cell::new(false);
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            let _held = ObserveDrop {
                response: Some(response),
                returned: &returned,
            };
            panic!("holder panicked");
        }));
        assert!(returned.get(), "teardown preserved the active unwind");
        assert_eq!(
            unwound.unwrap_err().downcast_ref::<&str>(),
            Some(&"holder panicked")
        );
    });
    assert_finished(&capture, "WARN", "panicked");
    let text = capture.text();
    let destroyed = text.lines().find(|line| line.contains(DESTROYED)).unwrap();
    assert!(destroyed.contains("batter.http{"), "{text}");
}

struct PanicsWhenAsked {
    pending: bool,
}

impl HttpBody for PanicsWhenAsked {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if std::mem::take(&mut self.pending) {
            return Poll::Pending;
        }
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"data")))))
    }

    fn is_end_stream(&self) -> bool {
        panic!("end asked");
    }
}

#[test]
fn a_question_that_unwinds_cancels_the_scope_at_once() {
    let capture = Capture::new();
    let escaped = Escaped::default();
    let (unwound, cancelled_at_once) = paused(&capture, async {
        let handle = ready();
        let kept = escaped.clone();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), move |scope| {
                        kept.keep(scope.context());
                        Body::new(PanicsWhenAsked { pending: false })
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        assert!(escaped.context().check().is_ok());
        assert!(!response.body().is_end_stream());
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            Pin::new(response.body_mut())
                .poll_frame(&mut Context::from_waker(std::task::Waker::noop()))
        }))
        .is_err();
        let cancelled_at_once = escaped.context().check();
        drop(response);
        (unwound, cancelled_at_once)
    });
    assert!(unwound);
    assert_eq!(cancelled_at_once, Err(Interruption::Cancelled));
    assert_finished(&capture, "WARN", "panicked");
}

mod kept;
mod wakers;
