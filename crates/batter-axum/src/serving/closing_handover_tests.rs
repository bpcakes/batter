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
            assert!(sent.is_ok(), "{by:?} {version} {asks:?} stalled");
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
