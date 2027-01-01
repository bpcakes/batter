// What the peer sent that no route took is still read after the close.
use super::*;
use futures_util::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};

// Hyper parses a pipelined request while the answer before it is still queued,
// and asks for its answer only once that is written: the connection closes first.
#[tokio::test(start_paused = true)]
async fn body_of_a_request_hyper_had_only_parsed_is_read_after_the_close() {
    let reused = Arc::new(AtomicBool::new(false));
    let mut served = Served::new(answers_early("x", 8192, &reused), 512);
    served.send(UPLOAD).await;
    served.read_to("xxx").await;
    served
        .send("zPOST / HTTP/1.1\r\nHost: test\r\nContent-Length: 9\r\n\r\n")
        .await;
    served.rest().await;
    assert!(served.closing.is_closing());
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading for the body"
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// The answer's headers left before the notice, so Hyper reads on to the request
// that came with the one it answers. That request is turned away, its body still
// on the way.
#[tokio::test(start_paused = true)]
async fn body_of_a_request_turned_away_is_read_after_the_close() {
    let release = Arc::new(Notify::new());
    let mut served = Served::new(streams(&release), 4096);
    served
        .send(&format!(
            "{NEXT}POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 9\r\n\r\n"
        ))
        .await;
    served.read_to("\r\n\r\nabc").await;
    served.closing.begin();
    release.notify_one();
    assert_eq!(served.rest().await, "def");
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading for the body"
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// Drain begins in the read that completes the head, so the request is parsed and
// turned away with the connection still idle, its body on the way.
#[tokio::test(start_paused = true)]
async fn body_of_a_request_drain_turned_away_is_read_after_the_close() {
    let app = Router::new().route("/", post(|| async { "ran" }));
    let mut served = Served::new(app, 512);
    served.drain_at_break.store(true, Ordering::Release);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 9\r\n")
        .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    served.send("\r\na").await;
    assert_eq!(served.rest().await, "");
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading for the body"
    );
    served.task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn bytes_waiting_when_drain_closes_an_idle_connection_are_read() {
    let app = Router::new().route("/", get(|| async { "done" }));
    let mut served = Served::new(app, 4096);
    served.send(NEXT).await;
    served.read_to("done").await;
    // No turn between these: the request waits unread when drain is seen.
    served.drain.cancel();
    served.send(NEXT).await;
    assert_eq!(served.rest().await, "");
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading what was waiting"
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// What the server takes off the socket and keeps from Hyper was read by nobody,
// although the upload before it was read to its end.
#[tokio::test(start_paused = true)]
async fn bytes_kept_from_hyper_are_followed_by_the_bounded_read() {
    let reused = Arc::new(AtomicBool::new(false));
    let mut served = Served::new(answers_early("x", 8192, &reused), 512);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\nab")
        .await;
    served.read_to("xxx").await;
    // The notice begins inside the read that takes this.
    served.send("z").await;
    served.rest().await;
    assert!(served.closing.is_closing());
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading for what may follow"
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// A body that failed was not read to its end, so what follows it is read off.
#[tokio::test(start_paused = true)]
async fn upload_that_failed_is_followed_by_the_bounded_read() {
    let route = |body: Body| async {
        match axum::body::to_bytes(body, 64).await {
            Ok(_) => "whole",
            Err(_) => "cut",
        }
    };
    let mut served = Served::new(Router::new().route("/", post(route)), 512);
    served.closing.begin();
    // The first byte of the body is not a chunk's size.
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\nZ")
        .await;
    assert!(served.rest().await.ends_with("cut"));
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading for what follows"
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// The refusal of an upload its route gave up, drained before Hyper's next turn.
#[tokio::test(start_paused = true)]
async fn drain_right_after_a_given_up_upload_still_reads_it() {
    let (give, mut taken) = tokio::sync::mpsc::unbounded_channel::<Body>();
    let route = move |body: Body| {
        let give = give.clone();
        async move {
            give.send(body).ok();
            "no"
        }
    };
    let mut served = Served::new(Router::new().route("/", post(route)), 512);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 100000\r\n\r\n")
        .await;
    served.read_to("\r\n\r\nno").await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    drop(taken.recv().await.unwrap());
    served.drain.cancel();
    tokio::time::sleep(Duration::from_millis(10)).await;
    served
        .client
        .write_all(&[b'b'; 100_000])
        .await
        .expect("the upload was reset");
}

#[tokio::test(start_paused = true)]
async fn drain_closes_an_idle_connection_without_answering_what_arrived_with_it() {
    let app = Router::new().route("/", get(|| async { "done" }));
    let mut served = Served::new(app, 4096);
    served.send(NEXT).await;
    served.read_to("done").await;
    served.drain.cancel();
    // Hyper would answer this head with a 400, were it still polled.
    served.send("G\0\0\r\n\r\n").await;
    assert_eq!(served.rest().await, "");
}

// An answer produced before retirement has no `Connection: close`, and Hyper is
// idle once it has read the rest of the upload, with that answer still queued.
// Both before the notice and after it, whether the reader has taken that rest.
// `None` is drain before the accept loop stops, which wakes no connection.
// HTTP/1.0 with keep-alive is kept too, behind an answer of known length.
#[tokio::test(start_paused = true)]
async fn bytes_behind_an_upload_leave_the_queued_answer_alone() {
    let garbled = "G\0\0\r\n\r\n";
    let preface = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let old =
        "POST / HTTP/1.0\r\nHost: test\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\na";
    for (by, upload) in [
        (Some(Retired::ByNotice), UPLOAD),
        (Some(Retired::ByNotice), old),
        (Some(Retired::ByDrain), UPLOAD),
        (None, UPLOAD),
    ] {
        for (behind, plain) in [(garbled, false), (garbled, true), (preface, false)] {
            for (first, then, takes_all) in [("", "b", true), ("b", "", false)] {
                let route = move |body: Body| async move {
                    tokio::spawn(async move {
                        let mut parts = body.into_data_stream();
                        parts.next().await;
                        if !takes_all {
                            std::future::pending::<()>().await;
                        }
                        while parts.next().await.is_some() {}
                    });
                    "x".repeat(8192)
                };
                let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
                let app = Router::new().route("/", post(route));
                let mut served = Served::under(&lifecycle, app, 512);
                if plain {
                    served.flushes.write_plainly();
                }
                served.send(upload).await;
                let mut wire = served.read_to("xxx").await;
                served.send(first).await;
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                match by {
                    Some(by) => served.retire(by),
                    None => lifecycle.request(),
                }
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                served.send(&format!("{then}{behind}")).await;
                wire.push_str(&served.rest().await);
                let case =
                    format!("{by:?} {behind:?} plain={plain} takes_all={takes_all} {upload:?}");
                assert_eq!(body_of(&wire), "x".repeat(8192), "{case}");
                assert!(served.flushes.shut_down(), "{case}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn request_hyper_only_buffered_is_read_after_the_close() {
    let app = Router::new().route("/", get(|| async { "done" }));
    let mut served = Served::new(app, 4096);
    served.closing.begin();
    timeout(Duration::from_secs(6), async {
        // A whole GET and the start of the next request arrive together.
        served
            .send(&format!(
                "{NEXT}POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 9\r\n\r\na"
            ))
            .await;
        assert!(served.rest().await.ends_with("done"));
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

#[tokio::test(start_paused = true)]
async fn bytes_that_arrived_after_hyper_stopped_reading_are_read_after_the_close() {
    let app = Router::new().route("/", get(|| async { StatusCode::SWITCHING_PROTOCOLS }));
    let mut served = Served::new(app, 64);
    timeout(Duration::from_secs(6), async {
        served.send(NEXT).await;
        served.read_to("HTTP/1.1 501 ").await;
        // The refusal holds Hyper off its reads. This one byte is all that
        // arrives, and it is taken off the socket before the close.
        served.send("G").await;
        served.rest().await;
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
