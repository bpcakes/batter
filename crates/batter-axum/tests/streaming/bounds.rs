//! The idle and total bounds end a body the application left running.

use super::support::{Escaped, assert_finished, budget, client, drain, get, next, paused, ready};
use crate::capture::Capture;
use axum::{
    body::{Body, Bytes, HttpBody},
    routing::get as route,
};
use batter_axum::{AdmittedRequest, BodyBudget, GuardedRouter};
use batter_core::{ConfigurationError, operation::Interruption};
use futures_util::stream;
use http_body::Frame;
use std::{
    convert::Infallible,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};
use tracing::{Instrument, instrument::WithSubscriber};

#[test]
fn a_pending_bodys_deadline_moves_to_the_runtime_polling_it() {
    let capture = Capture::new();
    let first = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let mut body = tracing::dispatcher::with_default(&capture.dispatch, || {
        first.block_on(async {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(|admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), |_| {
                            Body::from_stream(stream::pending::<Result<Bytes, Infallible>>())
                        })
                    }),
                ),
            )
            .await;
            let mut body = get(&app, "/").await.into_body();
            poll_fn(|cx| {
                assert!(Pin::new(&mut body).poll_frame(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            body
        })
    });
    let (frames, error, _) = paused(&capture, async {
        tokio::time::timeout(Duration::from_secs(30), until_error(&mut body))
            .await
            .expect("the second runtime drives the body's idle deadline")
    });
    assert_eq!(frames, 0);
    assert_eq!(error, "response body ended: idle_timeout");
    assert_finished(&capture, "WARN", "idle_timeout");
}

#[test]
fn polling_without_a_timer_driver_cancels_the_body_before_the_panic_escapes() {
    fn poll_pending(body: &mut Body) {
        let _ = Pin::new(body).poll_frame(&mut Context::from_waker(std::task::Waker::noop()));
    }
    let no_time = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for runtime in [None, Some(&no_time)] {
        let capture = Capture::new();
        let escaped = Escaped::default();
        let built = escaped.clone();
        let mut body = paused(&capture, async {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |request: AdmittedRequest| async move {
                        request.into_streaming_response(budget(60, 5), |scope| {
                            built.keep(scope.context());
                            Body::from_stream(stream::pending::<Result<Bytes, Infallible>>())
                        })
                    }),
                ),
            )
            .await;
            get(&app, "/").await.into_body()
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _entered = runtime.map(tokio::runtime::Runtime::enter);
            poll_pending(&mut body);
        }));
        assert!(result.is_err());
        assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
        assert_finished(&capture, "WARN", "panicked");
    }
}

/// One chunk every `every`, forever, ignoring every signal it was given.
fn endless(every: Duration) -> Body {
    Body::from_stream(stream::unfold((), move |()| async move {
        tokio::time::sleep(every).await;
        Some((Ok::<_, Infallible>(Bytes::from_static(b"tick;")), ()))
    }))
}

/// Poll frames until the body errors, returning the frames seen, the error and
/// the time it took on the paused clock.
async fn until_error(body: &mut Body) -> (usize, String, Duration) {
    let started = Instant::now();
    let mut frames = 0;
    loop {
        match next(body).await.expect("an endless body cannot complete") {
            Ok(_) => frames += 1,
            Err(error) => {
                let source = std::error::Error::source(&error).unwrap().to_string();
                return (frames, source, started.elapsed());
            }
        }
    }
}

#[test]
fn budget_rejects_zero_unrepresentable_and_inverted_bounds() {
    let second = Duration::from_secs(1);
    assert_eq!(
        BodyBudget::new(Duration::ZERO, second),
        Err(ConfigurationError::Zero("HTTP body total budget"))
    );
    assert_eq!(
        BodyBudget::new(second, Duration::ZERO),
        Err(ConfigurationError::Zero("HTTP body idle budget"))
    );
    assert_eq!(
        BodyBudget::new(Duration::MAX, second),
        Err(ConfigurationError::TooLarge("HTTP body total budget"))
    );
    // The total is capped at one year, well inside what Tokio can represent.
    let year = Duration::from_secs(365 * 24 * 60 * 60);
    assert_eq!(
        BodyBudget::new(year, second).map(BodyBudget::total),
        Ok(year)
    );
    assert_eq!(
        BodyBudget::new(year + second, second),
        Err(ConfigurationError::TooLarge("HTTP body total budget"))
    );
    // An idle wait as long as the total could never end the body first.
    for idle in [2 * second, second] {
        assert_eq!(
            BodyBudget::new(second, idle),
            Err(ConfigurationError::TooLarge("HTTP body idle budget"))
        );
    }
    assert!(BodyBudget::new(2 * second, second).is_ok());
}

#[test]
fn a_source_that_stops_producing_is_ended_at_the_idle_bound() {
    let capture = Capture::new();
    let escaped = Escaped::default();
    let (frames, error, elapsed) = paused(&capture, {
        let escaped = escaped.clone();
        async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), |scope| {
                            escaped.keep(scope.context());
                            // One frame, then nothing.
                            Body::from_stream(stream::unfold(true, |first| async move {
                                if !first {
                                    std::future::pending::<()>().await;
                                }
                                Some((Ok::<_, Infallible>(Bytes::from_static(b"first;")), false))
                            }))
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            until_error(response.body_mut()).await
        }
    });
    assert_eq!(frames, 1);
    assert_eq!(error, "response body ended: idle_timeout");
    assert_eq!(elapsed, Duration::from_secs(5));
    assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
    let event = assert_finished(&capture, "WARN", "idle_timeout");
    assert!(event.contains("bytes=6"), "{event}");
}

/// The idle bound is checked before a frame is accepted: a source that
/// becomes ready only after its armed wait expired, before the body was
/// polled again, does not extend the body.
#[test]
fn a_frame_ready_only_after_the_idle_bound_expired_is_not_accepted() {
    let capture = Capture::new();
    let late = paused(&capture, async {
        let handle = ready();
        let (sender, receiver) = mpsc::unbounded_channel::<Bytes>();
        let receiver = Arc::new(Mutex::new(Some(receiver)));
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| {
                    let receiver = receiver.lock().unwrap().take().unwrap();
                    async move {
                        admitted.into_streaming_response(budget(60, 5), move |_scope| {
                            Body::from_stream(stream::unfold(receiver, |mut receiver| async {
                                let frame = receiver.recv().await?;
                                Some((Ok::<_, Infallible>(frame), receiver))
                            }))
                        })
                    }
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        let body = response.body_mut();
        // Nothing is ready, so the first poll arms the idle bound.
        let first = poll_fn(|cx| Poll::Ready(Pin::new(&mut *body).poll_frame(cx))).await;
        assert!(first.is_pending());
        // The wait expires, and only then does the source become ready.
        tokio::time::advance(Duration::from_secs(6)).await;
        sender.send(Bytes::from_static(b"late;")).unwrap();
        next(body).await.expect("the body ended with an error")
    });
    let error = late.expect_err("a late frame was accepted");
    let source = std::error::Error::source(&error).unwrap().to_string();
    assert_eq!(source, "response body ended: idle_timeout");
    let event = assert_finished(&capture, "WARN", "idle_timeout");
    assert!(event.contains("bytes=0"), "{event}");
}

#[test]
fn a_source_that_never_stops_is_ended_at_the_total_bound() {
    let capture = Capture::new();
    let (frames, error, elapsed) = paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    // Every wait is well inside the idle bound.
                    admitted.into_streaming_response(budget(10, 5), |_scope| {
                        endless(Duration::from_secs(3))
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        until_error(response.body_mut()).await
    });
    assert_eq!(frames, 3);
    assert_eq!(error, "response body ended: deadline_exceeded");
    assert_eq!(elapsed, Duration::from_secs(10));
    let event = assert_finished(&capture, "WARN", "deadline_exceeded");
    assert!(event.contains("bytes=15"), "{event}");
}

/// A frame restarts the idle wait: three seconds apart never trips five.
#[test]
fn each_frame_restarts_the_idle_wait() {
    let capture = Capture::new();
    let (frames, error, elapsed) = paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(20, 5), |_scope| {
                        endless(Duration::from_secs(3))
                    })
                }),
            ),
        )
        .await;
        let mut response = get(&app, "/").await;
        until_error(response.body_mut()).await
    });
    assert_eq!(frames, 6);
    assert_eq!(error, "response body ended: deadline_exceeded");
    assert_eq!(elapsed, Duration::from_secs(20));
}

mod answers;
