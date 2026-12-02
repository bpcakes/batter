//! How an owned body is destroyed: application panics on each side of the
//! hand-over, the order of the completion event and application destructors,
//! and the request span's lifetime when an admitted request is kept.

use super::support::{
    Closed, DESTROYED, Escaped, FINISHED, Marker, assert_finished, budget, client, drain, finished,
    get, next, paused, paused_with, ready,
};
use crate::capture::{Capture, test_dispatch};
use axum::{
    body::{Body, Bytes, HttpBody},
    http::{Method, Request, StatusCode, header},
    response::IntoResponse,
    routing::get as route,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
};
use batter_core::operation::{Interruption, OperationContext};
use futures_util::{
    FutureExt,
    stream::{self, StreamExt},
};
use std::{
    io,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tracing_subscriber::prelude::*;

/// Return the panic that escaped the handler.
fn panicking_request(capture: &Capture, guarded: GuardedRouter) -> Box<dyn std::any::Any + Send> {
    paused(capture, async move {
        let handle = ready();
        let app = client(&handle, guarded).await;
        let request = tokio::spawn(async move { get(&app, "/").await });
        request.await.unwrap_err().into_panic()
    })
}

async fn retain_request(request: Request<Body>) -> AdmittedRequest {
    let kept = Arc::new(Mutex::new(None));
    let handle = ready();
    let policy = RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(Duration::from_secs(1)).unwrap(),
    )
    .with_failure_renderer(|_, _| StatusCode::SERVICE_UNAVAILABLE.into_response());
    let guarded = GuardedRouter::new().route(
        "/",
        route({
            let kept = kept.clone();
            move |admitted: AdmittedRequest| async move {
                *kept.lock().unwrap() = Some(admitted);
            }
        }),
    );
    let app = HttpBoundary::new(policy)
        .assemble(guarded)
        .await
        .unwrap()
        .in_process();
    assert_eq!(app.request(request).await.status(), StatusCode::OK);
    kept.lock().unwrap().take().unwrap()
}

#[test]
fn late_hand_over_releases_request_metadata_under_its_own_subscriber() {
    fn build(_: batter_axum::BodyScope) -> Body {
        Body::empty()
    }
    fn fail(_: batter_axum::BodyScope) -> Body {
        panic!("builder failed");
    }

    for (builder, outcome) in [(build as fn(_) -> _, "cancelled"), (fail, "panicked")] {
        let request_capture = Capture::new();
        let hand_over = Capture::new();
        paused(&request_capture, async {
            let request = Request::builder()
                .uri("/")
                .extension(Arc::new(Marker))
                .body(Body::empty())
                .unwrap();
            let admitted = retain_request(request).await;
            assert!(!request_capture.text().contains(DESTROYED));
            let result = tracing::dispatcher::with_default(&hand_over.dispatch, || {
                std::panic::catch_unwind(AssertUnwindSafe(|| {
                    drop(admitted.into_streaming_response(budget(60, 5), builder));
                }))
            });
            match result {
                Ok(()) => assert_eq!(outcome, "cancelled"),
                Err(primary) => {
                    assert_eq!(outcome, "panicked");
                    assert_eq!(primary.downcast_ref::<&str>(), Some(&"builder failed"));
                }
            }
        });
        assert!(request_capture.text().contains(DESTROYED));
        assert!(!hand_over.text().contains(DESTROYED));
        assert_finished(&request_capture, "WARN", outcome);
    }
}

#[test]
fn a_late_builder_panic_releases_the_last_request_capture_outside_the_unwind() {
    struct RequestHeader;
    impl AsRef<[u8]> for RequestHeader {
        fn as_ref(&self) -> &[u8] {
            b"request metadata"
        }
    }
    impl Drop for RequestHeader {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                panic!("request header released");
            }
        }
    }

    struct LastCapture(Arc<Mutex<Option<bool>>>);
    impl Drop for LastCapture {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = Some(std::thread::panicking());
        }
    }

    let capture = Capture::new();
    let released = Arc::new(Mutex::new(None));
    paused(&capture, async {
        let request = Request::builder()
            .uri("/")
            .header(
                "x-metadata",
                header::HeaderValue::from_maybe_shared(Bytes::from_owner(RequestHeader)).unwrap(),
            )
            .extension(Arc::new(LastCapture(released.clone())))
            .body(Body::empty())
            .unwrap();
        let admitted = retain_request(request).await;
        assert_eq!(*released.lock().unwrap(), None);
        let primary = std::panic::catch_unwind(AssertUnwindSafe(|| {
            admitted
                .into_streaming_response(budget(60, 5), |_| -> Body { panic!("builder failed") })
        }))
        .unwrap_err();
        assert_eq!(primary.downcast_ref::<&str>(), Some(&"builder failed"));
    });
    assert_eq!(*released.lock().unwrap(), Some(false));
    assert_finished(&capture, "WARN", "panicked");
}

#[test]
fn a_panicking_builder_still_cancels_the_scope_it_received_and_is_observed() {
    let capture = Capture::new();
    let escaped = Escaped::default();
    let kept = escaped.clone();
    let panicked = panicking_request(
        &capture,
        GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(budget(60, 5), |scope| -> Body {
                    kept.keep(scope.context());
                    panic!("builder failed")
                })
            }),
        ),
    );
    assert_eq!(panicked.downcast_ref::<&str>(), Some(&"builder failed"));
    assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
    // An application failure, not a peer that went away.
    let event = assert_finished(&capture, "WARN", "panicked");
    assert!(event.contains("bytes=0"), "{event}");
    assert!(!event.contains("builder failed"), "{event}");
}

#[test]
fn a_handler_that_panics_after_the_hand_over_is_observed_as_panicked() {
    let capture = Capture::new();
    let escaped = Escaped::default();
    let kept = escaped.clone();
    let panicked = panicking_request(
        &capture,
        GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                let response = admitted.into_streaming_response(budget(60, 5), |scope| {
                    kept.keep(scope.context());
                    Body::from_stream(stream::pending::<Result<Bytes, io::Error>>())
                });
                if std::hint::black_box(true) {
                    panic!("handler failed after the hand-over");
                }
                response
            }),
        ),
    );
    assert_eq!(
        panicked.downcast_ref::<&str>(),
        Some(&"handler failed after the hand-over")
    );
    assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
    let event = assert_finished(&capture, "WARN", "panicked");
    assert!(!event.contains("handler failed"), "{event}");
}

/// A transport's task catches a panicking poll and only then destroys the
/// body, outside the unwind. The body still names the panic, not the peer.
/// The unwind was the body's last call into its source, so its scope is
/// cancelled at once, before the body is destroyed: a context that escaped
/// the stream starts nothing more in between.
#[test]
fn a_stream_that_panics_while_polled_is_observed_as_panicked_when_destroyed() {
    let capture = Capture::new();
    let escaped = Escaped::default();
    let unwound = paused(&capture, {
        let kept = escaped.clone();
        let observed = escaped.clone();
        async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), |scope| {
                            kept.keep(scope.context());
                            Body::from_stream(stream::poll_fn(
                                |_| -> Poll<Option<Result<Bytes, io::Error>>> {
                                    panic!("stream failed")
                                },
                            ))
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            let unwound = AssertUnwindSafe(next(response.body_mut()))
                .catch_unwind()
                .await
                .is_err();
            assert_eq!(observed.context().check(), Err(Interruption::Cancelled));
            drop(response);
            unwound
        }
    });
    assert!(unwound);
    assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
    let event = assert_finished(&capture, "WARN", "panicked");
    assert!(!event.contains("stream failed"), "{event}");
}

/// Never produces a frame, and panics when asked whether it has ended.
struct EndQueryPanics {
    _marker: Marker,
}

impl http_body::Body for EndQueryPanics {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        panic!("end query failed")
    }
}

/// Neither a holder query nor destruction may enter the source to discover EOF.
#[test]
fn releasing_an_unpolled_body_uses_only_recorded_evidence() {
    let capture = Capture::new();
    let elsewhere = Capture::new();
    let escaped = Escaped::default();
    let kept = escaped.clone();
    paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), |scope| {
                        kept.keep(scope.context());
                        Body::new(EndQueryPanics { _marker: Marker })
                    })
                }),
            ),
        )
        .await;
        let response = get(&app, "/").await;
        tracing::dispatcher::with_default(&elsewhere.dispatch, || {
            tracing::dispatcher::get_default(|_| {
                assert!(!response.body().is_end_stream());
                assert_eq!(response.body().size_hint().exact(), None);
            });
            drop(response);
        });
    });
    assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
    assert_finished(&capture, "INFO", "dropped");
    assert!(capture.text().contains(DESTROYED));
    let foreign = elsewhere.text();
    assert!(!foreign.contains(FINISHED), "{foreign}");
    assert!(!foreign.contains(DESTROYED), "{foreign}");
}

/// Panics when first asked for its size, and records from its destructor
/// whether its scope was already cancelled and how many completion events
/// had been emitted by then.
struct SizeQueryPanics {
    scope: OperationContext,
    capture: Arc<Capture>,
    seen: Arc<Mutex<Option<(bool, usize)>>>,
}

impl http_body::Body for SizeQueryPanics {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
        Poll::Pending
    }

    fn size_hint(&self) -> http_body::SizeHint {
        panic!("size query failed")
    }
}

impl Drop for SizeQueryPanics {
    fn drop(&mut self) {
        let cancelled = self.scope.check() == Err(Interruption::Cancelled);
        *self.seen.lock().unwrap() = Some((cancelled, finished(&self.capture).len()));
    }
}

/// The hand-over asks the built body for its size. It owns the body first,
/// so a query that unwinds there ends it like any other: the scope cancelled
/// and one `panicked` event emitted before the application's body is
/// destroyed, and the panic still reaching the caller.
#[test]
fn a_size_query_that_panics_at_the_hand_over_ends_the_body_before_destroying_it() {
    let capture = Arc::new(Capture::new());
    let seen: Arc<Mutex<Option<(bool, usize)>>> = Arc::default();
    let panicked = panicking_request(&capture, {
        let (observed, seen) = (capture.clone(), seen.clone());
        GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(budget(60, 5), move |scope| {
                    Body::new(SizeQueryPanics {
                        scope: scope.context().clone(),
                        capture: observed,
                        seen,
                    })
                })
            }),
        )
    });
    assert_eq!(panicked.downcast_ref::<&str>(), Some(&"size query failed"));
    assert_eq!(*seen.lock().unwrap(), Some((true, 1)), "{}", capture.text());
    let event = assert_finished(&capture, "WARN", "panicked");
    assert!(!event.contains("size query failed"), "{event}");
}

/// A body its holder discards before its end is `dropped`, not a failure: here
/// Axum strips the body of a HEAD request routed to the GET handler, and
/// admission discards a response the handler built before its
/// response-construction budget ran out, even one under a head Hyper would
/// refuse, which Hyper was never handed.
#[test]
fn a_body_discarded_by_head_or_by_a_construction_timeout_is_observed_as_dropped() {
    for (head, length) in [(true, None), (false, None), (false, Some("+5"))] {
        let capture = Capture::new();
        let escaped = Escaped::default();
        let kept = escaped.clone();
        let status = paused(&capture, async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        let response = admitted.into_streaming_response(budget(60, 5), |scope| {
                            kept.keep(scope.context());
                            let mut built = axum::response::IntoResponse::into_response(
                                Body::from_stream(stream::pending::<Result<Bytes, io::Error>>()),
                            );
                            if let Some(length) = length {
                                built.headers_mut().insert(
                                    header::CONTENT_LENGTH,
                                    header::HeaderValue::from_static(length),
                                );
                            }
                            built
                        });
                        if !head {
                            // Outlasts the one-second construction budget.
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                        response
                    }),
                ),
            )
            .await;
            let method = if head { Method::HEAD } else { Method::GET };
            let request = Request::builder()
                .method(method)
                .uri("/")
                .body(Body::empty())
                .unwrap();
            app.request(request).await.status()
        });
        if head {
            assert_eq!(status, StatusCode::OK);
        } else {
            assert!(status.is_server_error(), "{status}");
        }
        assert_eq!(escaped.context().check(), Err(Interruption::Cancelled));
        let event = assert_finished(&capture, "INFO", "dropped");
        assert!(event.contains("bytes=0"), "{event}");
    }
}

/// An unpolled contentless response supplies no terminal evidence. A length
/// describing another response cannot mark this body completed.
#[test]
fn releasing_an_unpolled_contentless_response_is_observed_as_dropped() {
    for (method, status) in [
        (Method::GET, StatusCode::NOT_MODIFIED),
        (Method::GET, StatusCode::NO_CONTENT),
        (Method::HEAD, StatusCode::OK),
        (Method::CONNECT, StatusCode::OK),
    ] {
        let capture = Capture::new();
        let answered = paused(&capture, async move {
            let handle = ready();
            let handler = move |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(budget(60, 5), move |_scope| {
                    (status, [(header::CONTENT_LENGTH, "10")], Body::empty())
                })
            };
            let app = client(
                &handle,
                GuardedRouter::new().route("/", route(handler).connect(handler)),
            )
            .await;
            let request = Request::builder()
                .method(method)
                .uri("/")
                .body(Body::empty())
                .unwrap();
            app.request(request).await.status()
        });
        assert_eq!(answered, status);
        let event = assert_finished(&capture, "INFO", "dropped");
        assert!(event.contains("bytes=0"), "{event}");
    }
}

/// The completion event precedes the application's destructors, which may
/// panic, both when the stream ends and when the transport drops the body.
#[test]
fn the_completion_event_precedes_the_application_bodys_destruction() {
    for (ends, outcome) in [(true, "completed"), (false, "dropped")] {
        let capture = Capture::new();
        paused(&capture, async move {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), move |_scope| {
                            let marker = Marker;
                            let first =
                                stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"x"))]);
                            let rest = if ends {
                                stream::empty().boxed()
                            } else {
                                stream::pending().boxed()
                            };
                            Body::from_stream(first.chain(rest).map(move |item| {
                                let _owned = &marker;
                                item
                            }))
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            if ends {
                assert_eq!(drain(response.body_mut()).await, ("x".to_owned(), None));
            } else {
                assert!(next(response.body_mut()).await.unwrap().is_ok());
            }
            drop(response);
        });
        assert_finished(&capture, "INFO", outcome);
        let text = capture.text();
        let lines: Vec<_> = text.lines().collect();
        let finished = lines.iter().position(|line| line.contains(FINISHED));
        let destroyed: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(DESTROYED))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(destroyed.len(), 1, "{text}");
        assert!(finished.unwrap() < destroyed[0], "{text}");
    }
}

/// Refusal owes one error even for an empty source. Dropping another refused
/// response unpolled reports the same cancellation.
#[test]
fn a_refused_start_with_an_empty_body_is_reported_cancelled_unpolled() {
    let capture = Capture::new();
    let status = paused(&capture, async {
        let handle = ready();
        let app =
            client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(
                        |once: AdmittedRequest,
                         again: AdmittedRequest,
                         unpolled: AdmittedRequest| async move {
                            let admitted = once.into_streaming_response(budget(60, 5), |_scope| ());
                            // The request's one body already started.
                            let mut refused =
                                again.into_streaming_response(budget(60, 5), |_scope| ());
                            assert!(!refused.body().is_end_stream());
                            let error = next(refused.body_mut()).await.unwrap().unwrap_err();
                            assert_eq!(error.to_string(), "response body ended: cancelled");
                            assert!(refused.body().is_end_stream());
                            assert!(next(refused.body_mut()).await.is_none());
                            drop(unpolled.into_streaming_response(budget(60, 5), |_| ()));
                            admitted
                        },
                    ),
                ),
            )
            .await;
        get(&app, "/").await.status()
    });
    assert_eq!(status, StatusCode::OK);
    let events = finished(&capture);
    assert_eq!(events.len(), 3, "{}", capture.text());
    assert!(
        events[1].contains("body_outcome=\"cancelled\""),
        "{}",
        events[1]
    );
    let (refused, admitted) = (&events[0], &events[2]);
    assert!(refused.trim_start().starts_with("WARN"), "{refused}");
    assert!(refused.contains("body_outcome=\"cancelled\""), "{refused}");
    assert!(admitted.trim_start().starts_with("INFO"), "{admitted}");
    assert!(
        admitted.contains("body_outcome=\"completed\""),
        "{admitted}"
    );
}

/// The request span belongs to the observer. An admitted request the
/// application keeps beyond the response neither holds it open nor releases it
/// later under another subscriber.
#[test]
fn an_admitted_request_kept_beyond_its_response_does_not_hold_the_request_span() {
    let closed = Closed::default();
    let dispatch = test_dispatch::new(tracing_subscriber::registry().with(closed.clone()));
    let kept: Arc<Mutex<Option<AdmittedRequest>>> = Arc::default();
    paused_with(&dispatch, {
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
    assert!(kept.lock().unwrap().is_some());
    let names = closed.names();
    assert!(names.contains(&"batter.http"), "{names:?}");
}

/// A clean end advertised before the deadline stays final across that deadline.
/// A body first queried after expiry still owes its holder the error.
#[test]
fn an_empty_bodys_hint_and_next_poll_agree_across_expiry() {
    for polled_before_expiry in [false, true] {
        let capture = Capture::new();
        paused(&capture, async {
            let handle = ready();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(|admitted: AdmittedRequest| async move {
                        admitted.into_streaming_response(budget(60, 5), |_| ())
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            assert!(!response.body().is_end_stream());
            if polled_before_expiry {
                assert!(next(response.body_mut()).await.is_none());
                assert!(response.body().is_end_stream());
            }
            tokio::time::advance(Duration::from_secs(61)).await;
            assert_eq!(response.body().is_end_stream(), polled_before_expiry);
            if !polled_before_expiry {
                let error = next(response.body_mut()).await.unwrap().unwrap_err();
                assert_eq!(error.to_string(), "response body ended: deadline_exceeded");
            }
            assert!(next(response.body_mut()).await.is_none());
            assert!(response.body().is_end_stream());
        });
        if polled_before_expiry {
            assert_finished(&capture, "INFO", "completed");
        } else {
            assert_finished(&capture, "WARN", "deadline_exceeded");
        }
    }
}

/// Axum reads `size_hint()` after hand-over to synthesize `Content-Length` on
/// HEAD and to strip nonempty 2xx CONNECT bodies. Preserve the source hint
/// without reclassifying those contentless responses as length-declared.
#[test]
fn head_keeps_content_length_and_connect_strips_nonempty_body_from_source_size_hint() {
    for method in [Method::HEAD, Method::CONNECT] {
        let capture = Capture::new();
        let requested = method.clone();
        let (status, content_length, body) = paused(&capture, async move {
            let handle = ready();
            let handler = |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(budget(60, 5), |_scope| Body::from("hello"))
            };
            let app = client(
                &handle,
                GuardedRouter::new().route("/", route(handler).connect(handler)),
            )
            .await;
            let request = Request::builder()
                .method(requested)
                .uri("/")
                .body(Body::empty())
                .unwrap();
            let mut response = app.request(request).await;
            let status = response.status();
            let content_length = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = drain(response.body_mut()).await;
            (status, content_length, body)
        });
        assert_eq!(status, StatusCode::OK, "{method}");
        assert_eq!(body, (String::new(), None), "{method}");
        if method == Method::HEAD {
            assert_eq!(content_length.as_deref(), Some("5"));
        } else {
            assert_eq!(content_length, None);
        }
        let event = assert_finished(&capture, "INFO", "dropped");
        assert!(event.contains("bytes=0"), "{event}");
    }
}

/// A conditional GET and HEAD use the exact size of the same representation.
#[test]
fn conditional_get_keeps_the_representation_length_on_not_modified() {
    let capture = Capture::new();
    paused(&capture, async {
        let handle = ready();
        let app = client(
            &handle,
            GuardedRouter::new().route(
                "/",
                route(
                    |admitted: AdmittedRequest, headers: axum::http::HeaderMap| async move {
                        let status = if headers.contains_key(header::IF_NONE_MATCH) {
                            StatusCode::NOT_MODIFIED
                        } else {
                            StatusCode::OK
                        };
                        admitted.into_streaming_response(budget(60, 5), |_| {
                            (status, Body::from("hello"))
                        })
                    },
                ),
            ),
        )
        .await;
        for (request, status) in [
            (Request::head("/"), StatusCode::OK),
            (
                Request::get("/").header(header::IF_NONE_MATCH, "*"),
                StatusCode::NOT_MODIFIED,
            ),
        ] {
            let response = app.request(request.body(Body::empty()).unwrap()).await;
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|h| h.to_str().ok()),
                Some("5"),
                "{status}"
            );
            drop(response);
        }
    });
    let events = finished(&capture);
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| event.contains("body_outcome=\"dropped\"") && event.contains("bytes=0")),
        "{events:?}"
    );
}

/// Response parts drop before `OwnedBody` if the hand-over `size_hint()`
/// panics. Cancel the scope before propagating that panic so response
/// extensions holding the body context observe cancellation immediately.
#[test]
fn a_size_query_panic_cancels_the_scope_before_response_extensions_drop() {
    #[derive(Clone)]
    struct ExtensionDrop {
        scope: OperationContext,
        observed: Arc<Mutex<Option<(bool, bool)>>>,
    }
    impl Drop for ExtensionDrop {
        fn drop(&mut self) {
            let unwinding = std::thread::panicking();
            *self.observed.lock().unwrap() = Some((
                self.scope.check() == Err(Interruption::Cancelled),
                unwinding,
            ));
            // Exercise a secondary panic, while keeping regressions observable
            // as test failures even on a runner shared with other tests.
            if !unwinding {
                panic!("extension cleanup failed");
            }
        }
    }
    let capture = Arc::new(Capture::new());
    let body_seen: Arc<Mutex<Option<(bool, usize)>>> = Arc::default();
    let extension_seen: Arc<Mutex<Option<(bool, bool)>>> = Arc::default();
    let panicked = panicking_request(&capture, {
        let (observed_capture, body_seen, extension_seen) =
            (capture.clone(), body_seen.clone(), extension_seen.clone());
        GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(budget(60, 5), move |scope| {
                    let mut response =
                        axum::response::IntoResponse::into_response(Body::new(SizeQueryPanics {
                            scope: scope.context().clone(),
                            capture: observed_capture,
                            seen: body_seen,
                        }));
                    response.extensions_mut().insert(ExtensionDrop {
                        scope: scope.context().clone(),
                        observed: extension_seen,
                    });
                    response
                })
            }),
        )
    });
    assert_eq!(panicked.downcast_ref::<&str>(), Some(&"size query failed"));
    assert_eq!(*extension_seen.lock().unwrap(), Some((true, false)));
    assert_eq!(
        *body_seen.lock().unwrap(),
        Some((true, 1)),
        "{}",
        capture.text()
    );
    assert_finished(&capture, "WARN", "panicked");
}
