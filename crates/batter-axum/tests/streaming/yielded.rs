//! A transport can keep or clone a successful poll's answer past body teardown.
use super::support::{Escaped, assert_finished, budget, client, get, paused, ready};
use crate::capture::Capture;
use axum::{
    body::{Body, Bytes, HttpBody},
    http::{HeaderMap, HeaderValue},
    routing::get as route,
};
use batter_axum::{AdmittedRequest, BodyBudget, GuardedRouter};
use http_body::Frame;
use std::{
    convert::Infallible,
    error::Error,
    fmt,
    future::poll_fn,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

#[derive(Debug)]
struct Payload {
    _child: tracing::Span,
}

impl AsRef<[u8]> for Payload {
    fn as_ref(&self) -> &[u8] {
        b"payload"
    }
}

impl Drop for Payload {
    fn drop(&mut self) {
        tracing::info!("yielded payload released");
    }
}

impl fmt::Display for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("source error")
    }
}

impl Error for Payload {}

#[derive(Clone, Copy)]
enum Source {
    Data,
    Trailers,
    Error,
}

impl HttpBody for Source {
    type Data = Bytes;
    type Error = Payload;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Payload>>> {
        let parent = tracing::info_span!("payload_parent");
        let payload = Payload {
            _child: tracing::info_span!(parent: &parent, "payload_child"),
        };
        Poll::Ready(Some(match *self {
            Source::Data => Ok(Frame::data(Bytes::from_owner(payload))),
            Source::Trailers => {
                let mut value = HeaderValue::from_maybe_shared(Bytes::from_owner(payload)).unwrap();
                value.set_sensitive(true);
                let mut trailers = HeaderMap::new();
                trailers.append("x-result", HeaderValue::from_static("first"));
                trailers.append("x-result", value);
                Ok(Frame::trailers(trailers))
            }
            Source::Error => Err(payload),
        }))
    }
}

// A subscriber can evict a retained value while its dispatcher is borrowed.
fn drop_in_callback<T>(value: T) {
    let mut value = Some(value);
    tracing::dispatcher::get_default(|_| drop(value.take()));
}

fn hand_over(source: Source) {
    let application = Capture::new();
    let transport = Capture::new();
    let mut response = paused(&application, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |request: AdmittedRequest| async move {
                    request.into_streaming_response(budget(60, 5), |_| Body::new(source))
                }),
            ),
        )
        .await;
        get(&app, "/").await
    });
    tracing::dispatcher::with_default(&transport.dispatch, || {
        let Poll::Ready(Some(answer)) =
            Pin::new(response.body_mut()).poll_frame(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("source immediately ready")
        };
        assert!(application.text().contains("yielded payload released"));
        drop(response);
        match source {
            Source::Data => {
                let data = answer.unwrap().into_data().unwrap();
                let slice = data.slice(1..);
                drop(data);
                assert_eq!(slice, "ayload");
                drop_in_callback(slice);
            }
            Source::Trailers => {
                let trailers = answer.unwrap().into_trailers().unwrap();
                let mut values = trailers.get_all("x-result").iter();
                assert_eq!(values.next().unwrap(), "first");
                let last = values.next().unwrap().clone();
                drop(trailers);
                assert_eq!(last, "payload");
                assert!(last.is_sensitive());
                drop_in_callback(last);
            }
            Source::Error => {
                let error = answer.unwrap_err();
                tracing::warn!(display = %error, debug = ?error, "transport received error");
                let log = transport.text();
                assert!(log.contains("display=response body ended: failed"), "{log}");
                assert!(
                    log.contains("debug=")
                        && !log.contains("Payload")
                        && !log.contains("source error"),
                    "{log}"
                );
                assert!(
                    !std::iter::successors(Some(&error as &dyn Error), |&e| e.source())
                        .any(|e| e.is::<Payload>())
                );
                drop_in_callback(error);
            }
        }
    });
    assert_eq!(
        application
            .text()
            .matches("yielded payload released")
            .count(),
        1
    );
    assert!(!transport.text().contains("yielded payload released"));
    let (level, outcome) = match source {
        Source::Data => ("INFO", "dropped"),
        Source::Trailers => ("INFO", "completed"),
        Source::Error => ("WARN", "failed"),
    };
    assert_finished(&application, level, outcome);
}

#[test]
fn transport_can_drop_a_data_slice_inside_a_subscriber_callback() {
    hand_over(Source::Data);
}

#[test]
fn transport_can_drop_a_cloned_trailer_inside_a_subscriber_callback() {
    hand_over(Source::Trailers);
}

#[test]
fn transport_can_log_and_drop_a_failure_inside_a_subscriber_callback() {
    hand_over(Source::Error);
}

/// Yield a frame already built by the handler. Its first poll only moves it.
struct OneFrame(Option<Frame<Bytes>>);

impl HttpBody for OneFrame {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Ready(self.0.take().map(Ok))
    }
}

async fn one_frame(frame: Frame<Bytes>, budget: BodyBudget) -> Body {
    // Defer building the frame body to hand-over, preserving its sole owner.
    let frame = std::sync::Arc::new(std::sync::Mutex::new(Some(frame)));
    let handle = ready();
    let app =
        client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |request: AdmittedRequest| {
                    let frame = frame.lock().unwrap().take();
                    async move {
                        request.into_streaming_response(budget, |_| Body::new(OneFrame(frame)))
                    }
                }),
            ),
        )
        .await;
    get(&app, "/").await.into_body()
}

#[test]
fn transport_can_recover_the_unique_data_allocation() {
    paused(&Capture::new(), async {
        let data = Bytes::from(vec![7u8; 32]);
        let ptr = data.as_ptr();
        let mut body = one_frame(Frame::data(data), budget(60, 5)).await;
        let frame = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap()
            .unwrap();
        let mut recovered = frame
            .into_data()
            .unwrap()
            .try_into_mut()
            .expect("unique frame remains mutable");
        assert_eq!(recovered.as_ptr(), ptr);
        recovered[0] = 9;
        assert_eq!(recovered[0], 9);
    });
}

#[test]
fn a_shared_data_buffer_reaches_the_transport_as_an_independent_allocation() {
    paused(&Capture::new(), async {
        let original = Bytes::from(vec![7u8; 32]);
        let mut body = one_frame(Frame::data(original.clone()), budget(60, 5)).await;
        let frame = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap()
            .unwrap();
        let mut data = frame.into_data().unwrap().try_into_mut().unwrap();
        assert_eq!(&data[..], &original[..]);
        data[0] = 9;
        assert_eq!(original[0], 7);
    });
}

#[test]
fn trailer_validation_counts_against_the_current_frame_wait() {
    let capture = Capture::new();
    capture.block_on(async {
        // One source allocation backs every value. Copying the whole map would
        // scan 128 MiB after the source has already returned its ready frame.
        let value = HeaderValue::from_maybe_shared(Bytes::from(vec![b'x'; 128 * 1024])).unwrap();
        let mut trailers = HeaderMap::new();
        for _ in 0..1024 {
            trailers.append("x-trailer", value.clone());
        }
        let budget = BodyBudget::new(Duration::from_secs(60), Duration::from_micros(500)).unwrap();
        let mut body = one_frame(Frame::trailers(trailers), budget).await;
        let answer = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap();
        let Err(error) = answer else {
            panic!("late trailers accepted");
        };
        assert_eq!(error.to_string(), "response body ended: idle_timeout");
    });
    assert_finished(&capture, "WARN", "idle_timeout");
}

/// A live response needs its captured dispatchers for its completion event
/// and source destruction. Release the callback's borrow
/// before allowing its evicted response to drop.
#[test]
fn transport_can_return_a_live_response_from_a_dispatcher_callback_for_destruction() {
    let application = Capture::new();
    let transport = Capture::new();
    let escaped = Escaped::default();
    let kept = escaped.clone();
    let response = paused(&application, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |request: AdmittedRequest| async move {
                    // Return the input from the borrowed callback before
                    // constructing the owned response and capturing its dispatcher.
                    let source = tracing::dispatcher::get_default(|_| Source::Data);
                    request.into_streaming_response(budget(60, 5), |scope| {
                        kept.keep(scope.context());
                        Body::new(source)
                    })
                }),
            ),
        )
        .await;
        get(&app, "/").await
    });
    let mut slot = Some(response);
    tracing::dispatcher::with_default(&transport.dispatch, || {
        let mut evicted = tracing::dispatcher::get_default(|_| slot.take());
        assert!(escaped.context().check().is_ok());
        let body = evicted.as_mut().unwrap().body_mut();
        let data = Pin::new(body).poll_frame(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(data, Poll::Ready(Some(Ok(_)))));
        assert!(application.text().contains("yielded payload released"));
        assert!(!transport.text().contains("yielded payload released"));
        drop(evicted);
    });
    assert_eq!(
        escaped.context().check(),
        Err(batter_core::operation::Interruption::Cancelled)
    );
    assert_finished(&application, "INFO", "dropped");
}

#[test]
fn dropping_a_live_response_inside_a_dispatcher_callback_still_cancels_its_scope() {
    let application = Capture::new();
    let transport = Capture::new();
    let escaped = Escaped::default();
    let kept = escaped.clone();
    let response = paused(&application, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |request: AdmittedRequest| async move {
                    request.into_streaming_response(budget(60, 5), |scope| {
                        kept.keep(scope.context());
                        Body::new(Source::Data)
                    })
                }),
            ),
        )
        .await;
        get(&app, "/").await
    });
    let mut slot = Some(response);
    tracing::dispatcher::with_default(&transport.dispatch, || {
        let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tracing::dispatcher::get_default(|_| drop(slot.take()));
        }));
        assert!(dropped.is_err());
    });
    assert_eq!(
        escaped.context().check(),
        Err(batter_core::operation::Interruption::Cancelled)
    );
}
