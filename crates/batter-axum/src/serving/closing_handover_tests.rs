// The last answer leaves Hyper whole, and the server sends what is left of it.
use super::*;
use axum::http::Version;
use futures_util::StreamExt;

// The notice begins inside the read that ends the upload and brings malformed
// bytes with it.
#[tokio::test(start_paused = true)]
async fn notice_inside_the_read_that_brings_malformed_bytes() {
    for (behind, plain) in [
        ("G\0\0\r\n\r\n", true),
        ("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n", false),
    ] {
        let build = || Response::new(Body::from("x".repeat(8192)));
        let mut served = Served::new(reading_behind(build), 512);
        if plain {
            served.flushes.write_plainly();
        }
        served.send(UPLOAD).await;
        let mut wire = served.read_to("xxx").await;
        served.send(&format!("z{behind}")).await;
        let read = served.client.read_to_string(&mut wire);
        let _ = timeout(Duration::from_secs(30), read).await;
        assert!(served.closing.is_closing());
        assert_eq!(body_of(&wire), "x".repeat(8192), "{behind:?}");
    }
}

// Malformed bytes Hyper held before the notice, behind an upload whose reader
// takes its rest on the very turn that sees the notice.
#[tokio::test(start_paused = true)]
async fn malformed_bytes_hyper_already_holds_leave_the_queued_answer_alone() {
    for by in EITHER {
        for (behind, plain) in [
            ("G\0\0\r\n\r\n", true),
            ("G\0\0\r\n\r\n", false),
            ("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n", false),
        ] {
            let release = Arc::new(Notify::new());
            let free = release.clone();
            let route = move |body: Body| {
                let free = free.clone();
                async move {
                    tokio::spawn(async move {
                        let mut parts = body.into_data_stream();
                        free.notified().await;
                        while parts.next().await.is_some() {}
                    });
                    "x".repeat(8192)
                }
            };
            let mut served = Served::new(Router::new().route("/", post(route)), 512);
            if plain {
                served.flushes.write_plainly();
            }
            // One write, so that Hyper holds it all after its first read.
            let head = "POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n";
            served
                .send(&format!("{head}1\r\na\r\n0\r\n\r\n{behind}"))
                .await;
            let mut wire = served.read_to("xxx").await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            release.notify_one();
            served.retire(by);
            let read = served.client.read_to_string(&mut wire);
            let _ = timeout(Duration::from_secs(30), read).await;
            assert_eq!(
                body_of(&wire),
                "x".repeat(8192),
                "{by:?} {behind:?} plain={plain}"
            );
        }
    }
}

// A client may take none of its answer before its upload is away.
#[tokio::test(start_paused = true)]
async fn client_that_sends_its_whole_upload_first_gets_its_answer() {
    for by in EITHER {
        for (version, asks) in [("1.1", ""), ("1.1", "Connection: close\r\n"), ("1.0", "")] {
            let build = || Response::new(Body::from("x".repeat(65536)));
            let mut served = Served::new(reading_behind(build), 512);
            served
                .send(&format!(
                    "POST / HTTP/{version}\r\nHost: test\r\n{asks}Content-Length: 100000\r\n\r\na"
                ))
                .await;
            let mut wire = served.read_to("xxx").await;
            served.retire(by);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            let upload = served.client.write_all(&[b'b'; 99_999]);
            let sent = timeout(Duration::from_secs(1), upload).await;
            assert!(
                matches!(sent, Ok(Ok(()))),
                "{by:?} {version} {asks:?}: {sent:?}"
            );
            served.client.read_to_string(&mut wire).await.unwrap();
            assert_eq!(body_of(&wire).len(), 65536);
        }
    }
}

// Whether the route took no upload or all of it.
#[tokio::test(start_paused = true)]
async fn idle_connection_with_nothing_unread_is_let_go_at_once_in_drain() {
    let uploaded = "POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\nab";
    for request in [NEXT, uploaded] {
        let route = get(|| async { "done" }).post(|body: String| async move {
            assert_eq!(body, "ab");
            "done"
        });
        let mut served = Served::new(Router::new().route("/", route), 4096);
        served.send(request).await;
        served.read_to("done").await;
        let started = tokio::time::Instant::now();
        served.retire(Retired::ByDrain);
        served.task.await.unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO, "{request:?}");
    }
}

// Whatever the peer speaks and the route says, the last answer says that the
// connection closes and does not promise to keep it.
#[tokio::test(start_paused = true)]
async fn closing_answer_never_promises_keep_alive() {
    let asked = [
        ("1.1", ""),
        ("1.0", ""),
        ("1.0", "Connection: keep-alive\r\n"),
    ];
    let answered = [
        (Version::HTTP_11, ""),
        (Version::HTTP_11, "close"),
        (Version::HTTP_11, "keep-alive"),
        (Version::HTTP_10, ""),
    ];
    for (version, asks) in asked {
        for (answering, says) in answered {
            let route = move || async move {
                let mut answer = Response::new(Body::from("done"));
                *answer.version_mut() = answering;
                if !says.is_empty() {
                    let says = HeaderValue::from_static(says);
                    answer.headers_mut().insert(CONNECTION, says);
                }
                answer
            };
            let mut served = Served::new(Router::new().route("/", get(route)), 4096);
            served.closing.begin();
            served
                .send(&format!("GET / HTTP/{version}\r\nHost: test\r\n{asks}\r\n"))
                .await;
            let wire = served.rest().await;
            let case = format!("{version} {asks:?} {answering:?} {says:?}: {wire}");
            assert!(wire.contains("\r\nconnection: close\r\n"), "{case}");
            assert!(!wire.contains("keep-alive"), "{case}");
        }
    }
}

// A listener's own wrapper can hold something until the last answer is flushed,
// so the server flushes behind its last write and shuts down only behind that.
#[tokio::test(start_paused = true)]
async fn last_answer_is_flushed_before_the_transport_is_shut_down() {
    for by in EITHER {
        let release = Arc::new(Notify::new());
        let mut served = Served::new(streams(&release), 4096);
        served.send(NEXT).await;
        served.read_to("\r\n\r\nabc").await;
        served.retire(by);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        served.flushes.hold();
        release.notify_one();
        served.read_to("def").await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(!served.flushes.shut_down(), "{by:?} shut down unflushed");
        served.flushes.release();
        assert_eq!(served.rest().await, "");
        served.task.await.unwrap();
        assert!(served.flushes.shut_down_flushed(), "{by:?}");
    }
}

// Hyper can parse a second request behind an answer it has not written yet. That
// one is not routed, although no turn of the connection has seen the notice or
// the refusal that ends it.
#[test]
fn nothing_is_admitted_behind_the_exchange_that_ends_a_connection() {
    let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
    let behind_an_answer = |ended: &dyn Fn(&HttpClosing, &Exchange)| {
        let closing = HttpClosing::default();
        let exchange = Exchange::new(
            closing.clone(),
            CancellationToken::new(),
            lifecycle.signal(),
        );
        assert!(exchange.admit(Arc::default()));
        ended(&closing, &exchange);
        exchange.answering();
        exchange.encoded();
        exchange.admit(Arc::default())
    };
    assert!(behind_an_answer(&|_, _| {}), "a pipelined request");
    assert!(!behind_an_answer(&|closing, _| closing.begin()), "notice");
    assert!(
        !behind_an_answer(&|_, exchange| exchange.end_here()),
        "refusal"
    );
}

// Hyper is told at whatever point a retirement finds the exchange in flight, and
// told once.
// Takes a newly admitted exchange on to one of its stages.
type Reach = fn(&Exchange);

#[test]
fn hyper_is_told_of_a_retirement_wherever_it_finds_the_exchange() {
    let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
    let stages: [(&str, Reach); 4] = [
        ("handling", |_| {}),
        ("answered", Exchange::answered),
        ("answering", Exchange::answering),
        ("encoded", |exchange| {
            exchange.answering();
            exchange.encoded();
        }),
    ];
    for (stage, reach) in stages {
        let closing = HttpClosing::default();
        let exchange = Exchange::new(
            closing.clone(),
            CancellationToken::new(),
            lifecycle.signal(),
        );
        assert!(exchange.admit(Arc::default()));
        reach(&exchange);
        assert!(exchange.turn() == Turn::Poll, "{stage}: told unretired");
        closing.begin();
        assert!(exchange.turn() == Turn::Tell, "{stage}: not told");
        assert!(exchange.turn() == Turn::Poll, "{stage}: told twice");
    }
}

// A shutdown would pass off what was sent as all of it, to a peer that knows an
// answer's end only by the connection's.
#[tokio::test(start_paused = true)]
async fn failed_answer_of_a_retiring_connection_is_not_shut_down() {
    for by in EITHER {
        let release = Arc::new(Notify::new());
        let free = release.clone();
        let route = move || async move {
            let first = futures_util::stream::once(async { Ok("abc") });
            let then = futures_util::stream::once(async move {
                free.notified().await;
                Err::<&str, _>(io::Error::other("broken"))
            });
            Body::from_stream(first.chain(then))
        };
        let mut served = Served::new(Router::new().route("/", get(route)), 4096);
        served.send("GET / HTTP/1.0\r\n\r\n").await;
        served.read_to("\r\n\r\nabc").await;
        served.retire(by);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        release.notify_one();
        assert_eq!(served.rest().await, "");
        served.task.await.unwrap();
        assert!(!served.flushes.shut_down(), "{by:?}");
    }
}

// Hyper is done with such a connection as soon as it has encoded the answer, and
// goes on to shut it down. The server still holds most of the answer then.
#[tokio::test(start_paused = true)]
async fn given_up_upload_leaves_the_answer_whole_and_is_still_read() {
    for by in [None, Some(Retired::ByNotice), Some(Retired::ByDrain)] {
        let app = Router::new().route("/", post(|| async { "x".repeat(65536) }));
        let mut served = Served::new(app, 512);
        served
            .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 100000\r\n\r\na")
            .await;
        let mut wire = served.read_to("xxx").await;
        if let Some(by) = by {
            served.retire(by);
        }
        wire.push_str(&served.rest().await);
        assert_eq!(body_of(&wire).len(), 65536, "{by:?}");
        served
            .client
            .write_all(&[b'b'; 99_999])
            .await
            .unwrap_or_else(|error| panic!("{by:?} reset the upload: {error}"));
    }
}

// Past what Hyper's write buffer takes, so that it writes before it ends.
const LARGE: usize = 1 << 20;

// A body that knows its length, gives it all in one part and does not say that
// this was the last.
struct Counted(Option<axum::body::Bytes>);

impl http_body::Body for Counted {
    type Data = axum::body::Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, io::Error>>> {
        Poll::Ready(self.0.take().map(|data| Ok(http_body::Frame::data(data))))
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.0.as_ref().map_or(0, |data| data.len() as u64))
    }
}

fn counted() -> Response {
    Response::new(Body::new(Counted(Some("x".repeat(LARGE).into()))))
}

// A stream that declares its length, gives it all in one part and does not say
// that this was the last.
fn declared() -> Response {
    let part = Ok::<_, io::Error>("x".repeat(LARGE));
    let parts = Body::from_stream(futures_util::stream::iter([part]));
    ([("content-length", LARGE.to_string())], parts).into_response()
}

fn is_whole(wire: &str) -> bool {
    let body = body_of(wire);
    body.len() == LARGE && body.bytes().all(|byte| byte == b'x')
}

// Such an answer is complete before its stream ends. Were Hyper to keep the body
// until its next write, it could parse what follows the upload meanwhile, and
// answer that or fail on it.
#[tokio::test(start_paused = true)]
async fn queued_answer_framed_by_its_length_is_not_added_to() {
    let garbled = "G\0\0\r\n\r\n";
    let preface = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    // `None`: the notice begins inside the read that brings the bytes.
    for (by, answer) in [
        (Some(Retired::ByNotice), declared as fn() -> Response),
        (Some(Retired::ByDrain), declared),
        (None, declared),
        (Some(Retired::ByNotice), counted),
    ] {
        for (behind, plain) in [(garbled, false), (garbled, true), (preface, false)] {
            let mut served = Served::new(reading_behind(answer), 512);
            if plain {
                served.flushes.write_plainly();
            }
            served.send(UPLOAD).await;
            let mut wire = served.read_to("xxx").await;
            let rest = match by {
                Some(by) => {
                    served.retire(by);
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    "b"
                }
                None => "z",
            };
            let _ = served
                .client
                .write_all(format!("{rest}{behind}").as_bytes())
                .await;
            let read = served.client.read_to_string(&mut wire);
            let _ = timeout(Duration::from_secs(30), read).await;
            assert!(
                is_whole(&wire),
                "{by:?} {behind:?} plain={plain}: {} bytes",
                body_of(&wire).len()
            );
        }
    }
}

// The answer is framed by its length, so Hyper has it whole when the retirement
// comes. Were Hyper still taking it then, being told would stop it reading the
// upload of a request that closes its connection, and this peer sends all of
// that before it reads on.
#[tokio::test(start_paused = true)]
async fn upload_sent_first_behind_a_large_framed_answer_is_read_for_any_request() {
    for (version, asks) in [("1.1", ""), ("1.1", "Connection: close\r\n"), ("1.0", "")] {
        let mut served = Served::new(reading_behind(declared), 512);
        served
            .send(&format!(
                "POST / HTTP/{version}\r\nHost: test\r\n{asks}Content-Length: {LARGE}\r\n\r\na"
            ))
            .await;
        let mut wire = served.read_to("xxx").await;
        served.closing.begin();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let upload = vec![b'b'; LARGE - 1];
        let sent = timeout(Duration::from_secs(60), served.client.write_all(&upload)).await;
        assert!(matches!(sent, Ok(Ok(()))), "{version} {asks:?}: {sent:?}");
        served.client.read_to_string(&mut wire).await.unwrap();
        assert!(is_whole(&wire), "{version} {asks:?}");
    }
}

// More than the discard's allowance, all of it sent before the answer is read.
#[tokio::test(start_paused = true)]
async fn upload_beyond_the_allowance_sent_first_does_not_stall() {
    const UPLOADED: usize = 17 << 20;
    let build = || Response::new(Body::from("x".repeat(LARGE)));
    let mut served = Served::new(reading_behind(build), 512);
    served
        .send(&format!(
            "POST / HTTP/1.1\r\nHost: test\r\nContent-Length: {UPLOADED}\r\n\r\na"
        ))
        .await;
    let mut wire = served.read_to("xxx").await;
    served.closing.begin();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let upload = vec![b'b'; UPLOADED - 1];
    let sent = timeout(Duration::from_secs(60), served.client.write_all(&upload)).await;
    assert!(matches!(sent, Ok(Ok(()))), "{sent:?}");
    served.client.read_to_string(&mut wire).await.unwrap();
    assert!(is_whole(&wire));
}

// A body of unknown length ends in HTTP/1.0 with the connection, and its end
// writes nothing. Hyper can meet that end on an immediate second poll, behind
// its flush, and then asks for none in that turn. With an upload still open, the
// connection reads on meanwhile.
#[tokio::test(start_paused = true)]
async fn answer_that_ends_without_a_write_is_still_finished() {
    let route = |body: Body| async move {
        tokio::spawn(async move {
            let _unread = body;
            std::future::pending::<()>().await;
        });
        let mut polls = 0;
        Body::from_stream(futures_util::stream::poll_fn(move |_| {
            polls += 1;
            match polls {
                1 => Poll::Ready(Some(Ok::<_, io::Error>("abc"))),
                // Wakes nobody, so that only the connection itself comes back.
                2 => Poll::Pending,
                _ => Poll::Ready(None),
            }
        }))
    };
    for upload in ["", "Content-Length: 9\r\n"] {
        let mut served = Served::new(Router::new().route("/", post(route)), 4096);
        served.closing.begin();
        served
            .send(&format!("POST / HTTP/1.0\r\n{upload}\r\n"))
            .await;
        let wire = timeout(Duration::from_secs(30), served.rest()).await;
        let wire = wire.expect("the answer never ended");
        assert!(wire.ends_with("abc"), "{upload:?}: {wire}");
        assert!(served.flushes.shut_down_flushed(), "{upload:?}");
    }
}

// The handler has returned and Hyper does not have the answer yet. Hyper would
// take the end of file for a cut request and drop the answer.
#[tokio::test(start_paused = true)]
async fn half_close_before_hyper_has_the_answer_leaves_it_whole() {
    let half_close = Arc::new(std::sync::OnceLock::<Arc<AtomicBool>>::new());
    let closes = half_close.clone();
    // The peer's end is there from the moment the handler returns.
    let route = move || {
        let closes = closes.clone();
        async move {
            closes.get().unwrap().store(true, Ordering::Release);
            "answer"
        }
    };
    let mut served = Served::new(Router::new().route("/", get(route)), 4096);
    half_close.set(served.ended.clone()).unwrap();
    served.closing.begin();
    served.send(NEXT).await;
    assert!(served.rest().await.ends_with("answer"));
}

// Behind an upload, Hyper can take up a second request and poll its service twice
// in one turn of the connection, before that has told it that this answer is the
// last. It would then promise an HTTP/1.0 peer to keep the connection.
#[tokio::test(start_paused = true)]
async fn closing_header_holds_when_the_service_is_polled_twice_in_one_turn() {
    let closing = Arc::new(std::sync::OnceLock::<HttpClosing>::new());
    let begun = closing.clone();
    let first = post(|body: Body| async move {
        tokio::spawn(axum::body::to_bytes(body, 64));
        "ok"
    });
    let route = first.get(move || {
        let begun = begun.clone();
        async move {
            begun.get().unwrap().begin();
            "next"
        }
    });
    let mut served = Served::new(Router::new().route("/", route), 4096);
    closing.set(served.closing.clone()).unwrap();
    let keep = "Host: test\r\nConnection: keep-alive\r\n";
    served
        .send(&format!(
            "POST / HTTP/1.0\r\n{keep}Content-Length: 2\r\n\r\na"
        ))
        .await;
    served.read_to("ok").await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    served.send(&format!("bGET / HTTP/1.0\r\n{keep}\r\n")).await;
    let wire = served.rest().await;
    assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
    assert!(!wire.contains("keep-alive"), "{wire}");
}

// A listener's wrapper can be waiting on the peer to flush, as TLS is with
// ciphertext backed up. The connection leaves Hyper without that flush, and so
// reads a peer that sends its whole upload before it takes anything.
#[tokio::test(start_paused = true)]
async fn flush_that_waits_does_not_stall_a_peer_that_sends_first() {
    let route = |body: Body| async move {
        tokio::spawn(async move {
            let _unread = body;
            std::future::pending::<()>().await;
        });
        "x".repeat(100)
    };
    let mut served = Served::new(Router::new().route("/", post(route)), 512);
    served.flushes.hold();
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 100000\r\n\r\na")
        .await;
    served.read_to("xxx").await;
    served.closing.begin();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let upload = vec![b'b'; 99_999];
    let sent = timeout(Duration::from_secs(60), served.client.write_all(&upload)).await;
    assert!(matches!(sent, Ok(Ok(()))), "{sent:?}");
}
