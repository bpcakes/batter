use super::*;
use axum::{http::StatusCode, response::IntoResponse};
use std::sync::Mutex;
use tokio::sync::oneshot;

fn served_declared_afterwards(
    capture: &Capture,
    length: &'static str,
    source: fn() -> Body,
) -> String {
    capture.block_on(async {
        let served = serve(GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                let response =
                    admitted.into_streaming_response(budget(600, 300), move |_scope| source());
                ([(header::CONTENT_LENGTH, length)], response)
            }),
        ))
        .await;
        let mut client = served.request().await;
        let mut bytes = Vec::new();
        let _ = timeout(WAIT, client.read_to_end(&mut bytes)).await.unwrap();
        wait_for_finished(capture).await;
        served.shut_down().await;
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn ends_when_released(released: oneshot::Receiver<()>) -> Body {
    let first = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"hello"))]);
    let end = stream::once(released).filter_map(|_| std::future::ready(None));
    Body::from_stream(first.chain(end))
}

#[test]
fn a_source_ending_short_of_a_later_length_is_completed_beside_an_aborted_message() {
    let capture = Capture::new();
    let text = capture.block_on(async {
        let (release, released) = oneshot::channel();
        let released = Arc::new(Mutex::new(Some(released)));
        let served = serve(GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| {
                let released = released.lock().unwrap().take().unwrap();
                async move {
                    let response = admitted
                        .into_streaming_response(budget(600, 300), move |_scope| {
                            ends_when_released(released)
                        });
                    ([(header::CONTENT_LENGTH, "10")], response)
                }
            }),
        ))
        .await;
        let mut client = served.request().await;
        let mut bytes = Vec::new();
        timeout(WAIT, async {
            while !bytes.ends_with(b"\r\n\r\nhello") {
                assert_ne!(client.read_buf(&mut bytes).await.unwrap(), 0);
            }
        })
        .await
        .unwrap();
        assert!(finished(&capture).is_empty(), "{}", capture.text());
        release.send(()).unwrap();
        let _ = timeout(WAIT, client.read_to_end(&mut bytes)).await.unwrap();
        wait_for_finished(&capture).await;
        served.shut_down().await;
        String::from_utf8_lossy(&bytes).into_owned()
    });
    assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
    assert!(text.contains("\r\ncontent-length: 10\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\nhello"), "{text}");
    let event = assert_finished(&capture, "INFO", "completed");
    assert!(event.contains("bytes=5"), "{event}");
}

#[test]
fn a_source_pending_at_a_later_length_is_dropped_beside_a_complete_message() {
    let capture = Capture::new();
    let text = served_declared_afterwards(&capture, "5", || {
        let source = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"hello"))]);
        Body::from_stream(source.chain(stream::pending()))
    });
    assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
    assert!(text.contains("content-length: 5\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\nhello"), "{text}");
    let event = assert_finished(&capture, "INFO", "dropped");
    assert!(event.contains("bytes=5"), "{event}");
}

struct SizedOnlyLater {
    end_asked: AtomicBool,
    sent: bool,
}

impl http_body::Body for SizedOnlyLater {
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
        self.end_asked.store(true, Ordering::SeqCst);
        self.sent
    }

    fn size_hint(&self) -> SizeHint {
        match (self.end_asked.load(Ordering::SeqCst), self.sent) {
            (false, _) => SizeHint::default(),
            (true, false) => SizeHint::with_exact(5),
            (true, true) => SizeHint::with_exact(0),
        }
    }
}

#[test]
fn a_size_reported_only_after_the_hand_over_does_not_decide_the_outcome() {
    assert_chunked_hello(|| {
        Body::new(SizedOnlyLater {
            end_asked: AtomicBool::new(false),
            sent: false,
        })
        .into_response()
    });
}

#[test]
fn explicit_chunking_serves_an_exact_sized_body() {
    assert_chunked_hello(|| ([(header::TRANSFER_ENCODING, "chunked")], "hello").into_response());
}

fn assert_chunked_hello(build: fn() -> Response) {
    let capture = Capture::new();
    let text = capture.block_on(async {
        let served = serve(GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(budget(600, 300), |_scope| build())
            }),
        ))
        .await;
        let mut client = served.request().await;
        let mut text = String::new();
        timeout(WAIT, client.read_to_string(&mut text))
            .await
            .unwrap()
            .unwrap();
        wait_for_finished(&capture).await;
        served.shut_down().await;
        text
    });
    assert!(text.contains("transfer-encoding: chunked\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\n5\r\nhello\r\n0\r\n\r\n"), "{text}");
    let event = assert_finished(&capture, "INFO", "completed");
    assert!(event.contains("bytes=5"), "{event}");
}

static REFUSED_POLLS: AtomicUsize = AtomicUsize::new(0);

struct Counted(Body);

impl http_body::Body for Counted {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        REFUSED_POLLS.fetch_add(1, Ordering::SeqCst);
        Pin::new(&mut self.0).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

fn pending() -> Body {
    Body::new(Counted(Body::from_stream(stream::pending::<
        Result<Bytes, Infallible>,
    >())))
}

fn empty() -> Body {
    Body::new(Counted(Body::empty()))
}

fn early_hints(body: Body) -> Response {
    Response::builder()
        .status(StatusCode::EARLY_HINTS)
        .body(body)
        .unwrap()
}

fn length_beside_chunked(length: &'static str, body: Body) -> Response {
    Response::builder()
        .header(header::CONTENT_LENGTH, length)
        .header(header::TRANSFER_ENCODING, "chunked")
        .body(body)
        .unwrap()
}

#[test]
fn a_head_the_transport_refuses_is_not_detected() {
    const REPLACED: &str = "HTTP/1.1 500 ";
    const NOTHING: &str = "";
    fn owned(admitted: AdmittedRequest, built: fn() -> Response) -> Response {
        admitted.into_streaming_response(budget(600, 300), move |_scope| built())
    }
    type Case = (
        fn(AdmittedRequest) -> Response,
        &'static str,
        &'static str,
        &'static str,
    );
    let cases: [Case; 4] = [
        (
            |admitted| owned(admitted, || early_hints(pending())),
            REPLACED,
            "INFO",
            "dropped",
        ),
        (
            |admitted| owned(admitted, || early_hints(empty())),
            REPLACED,
            "INFO",
            "dropped",
        ),
        (
            |admitted| owned(admitted, || length_beside_chunked("0", pending())),
            NOTHING,
            "INFO",
            "completed",
        ),
        (
            |admitted| {
                let declared = || ([(header::CONTENT_LENGTH, "5")], empty()).into_response();
                (StatusCode::EARLY_HINTS, owned(admitted, declared)).into_response()
            },
            REPLACED,
            "INFO",
            "dropped",
        ),
    ];
    for (case, (handler, answered, level, outcome)) in cases.into_iter().enumerate() {
        REFUSED_POLLS.store(0, Ordering::SeqCst);
        let capture = Capture::new();
        let text = capture.block_on(async {
            let served = serve(GuardedRouter::new().route(
                "/",
                route(move |admitted: AdmittedRequest| async move { handler(admitted) }),
            ))
            .await;
            let mut client = served.request().await;
            let mut bytes = Vec::new();
            let _ = timeout(WAIT, client.read_to_end(&mut bytes)).await.unwrap();
            wait_for_finished(&capture).await;
            served.shut_down().await;
            String::from_utf8_lossy(&bytes).into_owned()
        });
        if answered.is_empty() {
            assert!(text.is_empty(), "case {case}: {text}");
        } else {
            assert!(text.starts_with(answered), "case {case}: {text}");
        }
        let event = assert_finished(&capture, level, outcome);
        assert!(event.contains("bytes=0"), "case {case}: {event}");
        assert_eq!(REFUSED_POLLS.load(Ordering::SeqCst), 0, "case {case}");
    }
}

#[test]
fn head_and_get_release_an_empty_source_with_different_evidence() {
    for (request, outcome) in [
        (
            b"HEAD / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".as_slice(),
            "dropped",
        ),
        (GET, "completed"),
    ] {
        let capture = Capture::new();
        capture.block_on(async {
            let served = serve(GuardedRouter::new().route(
                "/",
                route(|admitted: AdmittedRequest| async move {
                    admitted.into_streaming_response(budget(60, 5), |_| Body::empty())
                }),
            ))
            .await;
            let mut socket = TcpStream::connect(served.address).await.unwrap();
            socket.write_all(request).await.unwrap();
            let mut text = String::new();
            timeout(WAIT, socket.read_to_string(&mut text))
                .await
                .unwrap()
                .unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 200 "), "{text}");
            assert!(body.is_empty(), "{text}");
            wait_for_finished(&capture).await;
            served.shut_down().await;
        });
        assert_finished(&capture, "INFO", outcome);
    }
}
