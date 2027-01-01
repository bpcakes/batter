// What becomes of a request body around a close.
use super::*;
use axum::http::Version;
use axum::{body::Bytes, routing::get};
use futures_util::StreamExt;
use http_body::Body as _;
use std::future::poll_fn;
use std::sync::Arc;
use tokio::sync::mpsc;

type Reports = mpsc::UnboundedReceiver<Option<Bytes>>;

// Answers at once; a task then reads the upload once `release` allows, and
// reports what it got, `None` for a cut body.
fn reads_later(answer: &'static str, reps: usize, release: &Arc<Notify>) -> (Router, Reports) {
    let (report, reports) = mpsc::unbounded_channel();
    let release = release.clone();
    let route = move |body: Body| async move {
        tokio::spawn(async move {
            release.notified().await;
            let read = axum::body::to_bytes(body, 64).await;
            report.send(read.ok()).unwrap();
        });
        answer.repeat(reps)
    };
    (Router::new().route("/", post(route)), reports)
}

// The server has the whole answer, so the upload is cut although the answer is
// still on its way and the rest of the upload follows.
#[tokio::test]
async fn upload_still_arriving_behind_an_answer_taken_whole_is_cut_with_an_error() {
    within(async {
        let release = Arc::new(Notify::new());
        release.notify_one();
        let (app, mut reports) = reads_later("x", 8192, &release);
        let mut served = Served::new(app, 512);
        served.send(UPLOAD).await;
        let mut wire = served.read_to("xxx").await;
        served.closing.begin();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        served.send("b").await;
        wire.push_str(&served.rest().await);
        assert_eq!(body_of(&wire), "x".repeat(8192));
        assert_eq!(
            reports.recv().await,
            Some(None),
            "a cut upload read as whole"
        );
    })
    .await;
}

#[tokio::test]
async fn handler_still_reading_at_retirement_finishes_and_closes() {
    for by in EITHER {
        within(async {
            let route = |body: Body| async {
                axum::body::to_bytes(body, 64)
                    .await
                    .unwrap()
                    .len()
                    .to_string()
            };
            let mut served = Served::new(Router::new().route("/", post(route)), 512);
            served.send(UPLOAD).await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            served.retire(by);
            served.send("b").await;
            let wire = served.rest().await;
            assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
            assert_eq!(body_of(&wire), "2");
        })
        .await;
    }
}

// C3: an answer already out does not wait for its upload, and the reader learns
// that the upload was cut.
#[tokio::test(start_paused = true)]
async fn retirement_after_an_early_answer_closes_at_once_although_its_upload_is_open() {
    for by in EITHER {
        let release = Arc::new(Notify::new());
        release.notify_one();
        let (app, mut reports) = reads_later("ok", 1, &release);
        let mut served = Served::new(app, 512);
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\nok").await;
        served.retire(by);
        let started = tokio::time::Instant::now();
        assert_eq!(
            timeout(Duration::from_secs(60), served.rest()).await,
            Ok(String::new()),
            "{by:?} did not close the connection"
        );
        assert_eq!(started.elapsed(), Duration::ZERO, "{by:?}");
        assert_eq!(
            reports.recv().await,
            Some(None),
            "a cut upload read as whole"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn closing_answer_with_a_paused_upload_is_closed_at_once_and_read_for_five_seconds() {
    let release = Arc::new(Notify::new());
    release.notify_one();
    let (app, mut reports) = reads_later("ok", 1, &release);
    let mut served = Served::new(app, 512);
    served.closing.begin();
    let started = tokio::time::Instant::now();
    served.send(UPLOAD).await;
    served.read_to("\r\n\r\nok").await;
    served.rest().await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        reports.recv().await,
        Some(None),
        "a cut upload read as whole"
    );
    // The peer keeps its half open: what it sends is read up to the time bound.
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err()
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// C2: an upload over before the notice leaves an idle connection, which owes one
// more answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_answered_upload_over_before_the_notice_leaves_the_connection_idle() {
    within(async {
        let release = Arc::new(Notify::new());
        release.notify_one();
        let (app, mut reports) = reads_later("ok", 1, &release);
        let app = app.route("/next", get(|| async { "next" }));
        let mut served = Served::new(app, 512);
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\nok").await;
        served.send("b").await;
        assert_eq!(reports.recv().await, Some(Some(Bytes::from("ab"))));
        served.closing.begin();
        served
            .send("GET /next HTTP/1.1\r\nHost: test\r\n\r\n")
            .await;
        let wire = served.rest().await;
        assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
        assert_eq!(body_of(&wire), "next");
    })
    .await;
}

// Hyper reads a body's first part unasked, so it can go on to the next request
// before the first upload's reader has taken anything.
#[tokio::test(start_paused = true)]
async fn upload_that_outlived_its_request_says_nothing_about_the_next() {
    let release = Arc::new(Notify::new());
    let (app, mut reports) = reads_later("ok", 1, &release);
    let mut served = Served::new(app, 512);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 1\r\n\r\na")
        .await;
    served.read_to("\r\n\r\nok").await;
    served.send(UPLOAD).await;
    served.read_to("\r\n\r\nok").await;
    release.notify_one();
    assert_eq!(reports.recv().await, Some(Some(Bytes::from("a"))));
    // The second upload is still arriving, so its connection is not idle.
    served.closing.begin();
    assert_eq!(
        timeout(Duration::from_secs(60), served.rest()).await,
        Ok(String::new())
    );
}

#[tokio::test(start_paused = true)]
async fn upload_its_route_left_unread_leaves_the_connection_idle() {
    let app = Router::new()
        .route("/", post(|| async { "ok" }))
        .route("/next", get(|| async { "next" }));
    let mut served = Served::new(app, 512);
    // Hyper reads the byte nothing asked for, and keeps the connection.
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 1\r\n\r\na")
        .await;
    served.read_to("\r\n\r\nok").await;
    served.closing.begin();
    assert!(
        timeout(Duration::from_secs(60), served.client.read_u8())
            .await
            .is_err(),
        "an idle connection was closed on the notice"
    );
    served
        .send("GET /next HTTP/1.1\r\nHost: test\r\n\r\n")
        .await;
    assert!(served.rest().await.ends_with("next"));
}

// Hyper ends these connections by itself: the request asks to close or is
// HTTP/1.0, or the route's answer says close or is HTTP/1.0. Retirement cuts
// their uploads like any other, and still takes what the peer goes on sending.
#[tokio::test(start_paused = true)]
async fn upload_behind_an_answer_that_ends_the_connection_anyway_is_cut_and_still_discarded() {
    for by in EITHER {
        for (version, asks, answering) in [
            ("1.1", "Connection: close\r\n", ""),
            ("1.0", "", ""),
            // An answer of unknown length in HTTP/1.0 ends by closing.
            ("1.0", "Connection: keep-alive\r\n", "streamed"),
            ("1.1", "", "says close"),
            ("1.1", "", "is HTTP/1.0"),
        ] {
            let (report, mut reports) = mpsc::unbounded_channel();
            let route = move |body: Body| {
                let report = report.clone();
                async move {
                    tokio::spawn(async move {
                        let read = axum::body::to_bytes(body, 100_000).await;
                        report.send(read.map(|read| read.len()).ok()).unwrap();
                    });
                    let text = "x".repeat(65536);
                    let unsized_one = matches!(answering, "streamed" | "is HTTP/1.0");
                    let mut answer = Response::new(if unsized_one {
                        let part = Ok::<_, std::io::Error>(text);
                        Body::from_stream(futures_util::stream::iter([part]))
                    } else {
                        Body::from(text)
                    });
                    if answering == "says close" {
                        let close = HeaderValue::from_static("close");
                        answer.headers_mut().insert(CONNECTION, close);
                    }
                    if answering == "is HTTP/1.0" {
                        *answer.version_mut() = Version::HTTP_10;
                    }
                    answer
                }
            };
            let mut served = Served::new(Router::new().route("/", post(route)), 512);
            let case = format!("{by:?} HTTP/{version} {asks:?} {answering:?}");
            let head = format!("POST / HTTP/{version}\r\nHost: test\r\n{asks}");
            served
                .send(&format!("{head}Content-Length: 100000\r\n\r\na"))
                .await;
            let mut wire = served.read_to("xxx").await;
            served.retire(by);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            let rest = "b".repeat(99999);
            let sent = timeout(Duration::from_secs(1), served.send(&rest)).await;
            assert!(sent.is_ok(), "the upload was no longer taken: {case}");
            assert_eq!(reports.recv().await, Some(None), "{case}");
            wire.push_str(&served.rest().await);
            assert_eq!(body_of(&wire).len(), 65536, "{case}");
        }
    }
}

// The limit the README states: an answer does not wait for an upload its reader
// has not taken, even one that has arrived, and the reader is told it was cut.
#[tokio::test(start_paused = true)]
async fn arrived_upload_not_yet_taken_is_cut_with_an_error_not_shortened() {
    let chunked = "Transfer-Encoding: chunked\r\n\r\n1\r\na\r\n1\r\nb\r\n0\r\n\r\n";
    let counted = "Content-Length: 2\r\n\r\na";
    for (upload, rest) in [(chunked, ""), (counted, "b")] {
        let release = Arc::new(Notify::new());
        let (app, mut reports) = reads_later("ok", 1, &release);
        let mut served = Served::new(app, 512);
        served
            .send(&format!("POST / HTTP/1.1\r\nHost: test\r\n{upload}"))
            .await;
        served.read_to("\r\n\r\nok").await;
        served.send(rest).await;
        served.closing.begin();
        assert_eq!(served.rest().await, "");
        release.notify_one();
        assert_eq!(
            reports.recv().await,
            Some(None),
            "{upload:?} did not end in an error"
        );
    }
}

// What Hyper had taken in whole is still read, as the README says.
#[tokio::test(start_paused = true)]
async fn upload_taken_in_whole_before_the_close_is_still_read_after_it() {
    let release = Arc::new(Notify::new());
    let (app, mut reports) = reads_later("ok", 1, &release);
    let mut served = Served::new(app, 512);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\nab")
        .await;
    served.read_to("\r\n\r\nok").await;
    served.closing.begin();
    assert_eq!(served.rest().await, "");
    served.task.await.unwrap();
    release.notify_one();
    assert_eq!(reports.recv().await, Some(Some(Bytes::from("ab"))));
}

// The other half of that limit: such a connection counts as busy, so a notice
// closes it after its answer and it gets no further request.
#[tokio::test(start_paused = true)]
async fn connection_whose_arrived_upload_is_not_taken_gets_no_further_answer() {
    let release = Arc::new(Notify::new());
    let (app, _reports) = reads_later("ok", 1, &release);
    let app = app.route("/next", get(|| async { "next" }));
    let mut served = Served::new(app, 512);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\nab")
        .await;
    served.read_to("\r\n\r\nok").await;
    served.closing.begin();
    let _ = served
        .client
        .write_all(b"GET /next HTTP/1.1\r\nHost: test\r\n\r\n")
        .await;
    assert_eq!(served.rest().await, "");
}

// An end of file with the upload still arriving is a cut upload, and its reader
// has to hear of it: in the handler, and in a body read behind the answer.
#[tokio::test(start_paused = true)]
async fn peer_half_close_cuts_an_arriving_upload_on_a_retiring_connection() {
    let read = |body: Body| async move {
        match axum::body::to_bytes(body, 64).await {
            Ok(_) => "whole",
            Err(_) => "cut",
        }
    };
    let behind_the_answer = move |body: Body| async move {
        let first = futures_util::stream::once(async { Ok::<_, io::Error>("first ") });
        let then = futures_util::stream::once(async move { Ok(read(body).await) });
        Body::from_stream(first.chain(then))
    };
    let app = Router::new()
        .route("/", post(read))
        .route("/streamed", post(behind_the_answer));
    for path in ["/", "/streamed"] {
        let mut served = Served::new(app.clone(), 512);
        served
            .send(&format!(
                "POST {path} HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\na"
            ))
            .await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        served.closing.begin();
        served.client.shutdown().await.unwrap();
        let wire = timeout(Duration::from_secs(60), served.rest())
            .await
            .expect("the end of file was kept from the upload");
        assert!(wire.contains("cut"), "{path}: {wire}");
    }
}

// C1: the discard after a close ends by size as well as by time.
#[tokio::test]
async fn discard_after_the_close_stops_at_its_byte_bound() {
    within(async {
        let app = Router::new().route("/", post(|| async { "ok" }));
        let mut served = Served::new(app, 64 * 1024);
        served.closing.begin();
        let head = "POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 1000000000\r\n\r\n";
        served.send(head).await;
        served.read_to("\r\n\r\nok").await;
        // One byte first, so that the reads that follow do not end on the bound.
        served.send("a").await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let chunk = [b'a'; 64 * 1024];
        let mut sent = 0;
        while served.client.write_all(&chunk).await.is_ok() {
            sent += chunk.len();
            assert!(sent < 17 * 1024 * 1024, "still read past the bound");
        }
        let read = served.taken.load(Ordering::Acquire);
        assert_eq!(read, head.len() + 16 * 1024 * 1024);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn upload_ended_by_trailers_is_not_waited_for() {
    let read = |mut body: Body| async move {
        // A reader may stop at the trailers, which end the message.
        while let Some(part) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            if part.unwrap().is_trailers() {
                break;
            }
        }
        "ok"
    };
    let mut served = Served::new(Router::new().route("/", post(read)), 512);
    served.closing.begin();
    let started = tokio::time::Instant::now();
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nx-sum: 1\r\n\r\n")
        .await;
    assert!(served.rest().await.ends_with("ok"));
    served.task.await.unwrap();
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "a complete upload was waited for"
    );
}

#[tokio::test(start_paused = true)]
async fn upload_ended_by_the_close_itself_is_still_read_after_it() {
    let route = |body: Body| async {
        tokio::spawn(async move {
            let mut parts = body.into_data_stream();
            // Goes on past the error the close puts in the stream.
            while parts.next().await.is_some() {}
        });
        "ok"
    };
    let mut served = Served::new(Router::new().route("/", post(route)), 512);
    served.closing.begin();
    served.flushes.close_slowly();
    timeout(Duration::from_secs(12), async {
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\nok").await;
        assert_eq!(served.rest().await, "");
        assert!(
            timeout(Duration::from_secs(1), &mut served.task)
                .await
                .is_err()
        );
        served.task.await.unwrap();
    })
    .await
    .expect("the connection was still held");
}
