//! Request metadata retained past handler completion and released by a late body start.
use super::support::{DESTROYED, Marker, assert_finished, budget, paused, ready};
use crate::capture::Capture;
use axum::{
    body::{Body, Bytes},
    http::{Request, StatusCode, header},
    response::IntoResponse,
    routing::get as route,
};
use batter_axum::{
    AdmittedRequest, GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
};
use std::{
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    time::Duration,
};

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
fn the_last_responder_retained_in_the_source_releases_metadata_under_its_request() {
    let request_capture = Capture::new();
    let hand_over = Capture::new();
    paused(&request_capture, async {
        let request = Request::get("/")
            .extension(Arc::new(Marker))
            .body(Body::empty())
            .unwrap();
        let admitted = retain_request(request).await;
        let responder = admitted.interruption_responder().clone();
        tracing::dispatcher::with_default(&hand_over.dispatch, || {
            let response = admitted.into_streaming_response(budget(60, 5), |_| {
                Body::from_stream(futures_util::stream::once(async move {
                    drop(responder);
                    Ok::<_, std::io::Error>(Bytes::new())
                }))
            });
            assert!(!request_capture.text().contains(DESTROYED));
            drop(response);
        });
    });
    assert!(request_capture.text().contains(DESTROYED));
    assert!(!hand_over.text().contains(DESTROYED));
    assert_finished(&request_capture, "WARN", "cancelled");
}

#[test]
fn the_last_responder_releases_metadata_inside_a_borrowed_dispatcher() {
    struct Released(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Released {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let capture = Capture::new();
    paused(&capture, async {
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let request = Request::get("/")
            .extension(Arc::new(Released(released.clone())))
            .body(Body::empty())
            .unwrap();
        let admitted = retain_request(request).await;
        let responder = admitted.interruption_responder().clone();
        drop(admitted);
        assert!(!released.load(std::sync::atomic::Ordering::SeqCst));
        let mut last = Some(responder);
        tracing::dispatcher::get_default(|_| drop(last.take()));
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
    });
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
