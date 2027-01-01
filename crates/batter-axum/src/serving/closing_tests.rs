use super::*;
use crate::serving::forced_close::Gate;
use axum::{
    middleware,
    routing::{get, post},
};
use batter_core::lifecycle::ShutdownHandle;
use std::sync::atomic::AtomicUsize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;
use tokio::time::timeout;

#[path = "closing_harness.rs"]
mod harness;
use harness::*;

#[path = "closing_handover_tests.rs"]
mod handover;
#[path = "closing_hyper_tests.rs"]
mod hyper_relied_on;
#[path = "closing_refusal_tests.rs"]
mod refusal;
#[path = "closing_reset_tests.rs"]
mod reset;
#[path = "closing_shape_tests.rs"]
mod shapes;
#[path = "closing_unread_tests.rs"]
mod unread;
#[path = "closing_upload_tests.rs"]
mod upload;

#[tokio::test]
async fn notice_in_final_upload_read_blocks_pipelined_dispatch() {
    within(async {
        let reused = Arc::new(AtomicBool::new(false));
        let mut served = Served::new(answers_early("x", 8192, &reused), 512);
        served.send(UPLOAD).await;
        let mut wire = served.read_to("xxx").await;
        served.send(&format!("z{NEXT}")).await;
        wire.push_str(&served.rest().await);
        assert!(served.closing.is_closing());
        assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
        assert_eq!(body_of(&wire), "x".repeat(8192));
    })
    .await;
}

#[tokio::test]
async fn request_not_yet_routed_when_retirement_begins_never_is() {
    within(async {
        let reused = Arc::new(AtomicBool::new(false));
        let mut served = Served::new(answers_early("x", 8192, &reused), 512);
        served.flushes.hold();
        served.send(UPLOAD).await;
        let mut wire = served.read_to("xxx").await;
        served.send(&format!("y{NEXT}")).await;
        served.marked.notified().await;
        // The whole answer leaves Hyper's queue while its flush stays pending,
        // so the notice's wake is the first poll of the GET's answer.
        while body_of(&wire).len() < 8192 {
            wire.push(char::from(served.client.read_u8().await.unwrap()));
        }
        served.closing.begin();
        tokio::task::yield_now().await;
        served.flushes.release();
        wire.push_str(&served.rest().await);
        assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
        assert_eq!(body_of(&wire), "x".repeat(8192));
    })
    .await;
}

#[tokio::test]
async fn pipelined_requests_are_all_answered_without_retirement() {
    within(async {
        let app = Router::new().route("/", get(|| async { "done" }));
        let mut served = Served::new(app, 4096);
        served.send(&format!("{NEXT}{NEXT}")).await;
        served.read_to("done").await;
        served.read_to("done").await;
        served.send(NEXT).await;
        let third = served.read_to("done").await;
        assert!(!third.contains("connection: close"), "{third}");
    })
    .await;
}

#[tokio::test]
async fn drain_requested_inside_an_answer_blocks_the_pipelined_request() {
    within(async {
        let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
        let reused = Arc::new(AtomicBool::new(false));
        let (seen, drain) = (reused.clone(), lifecycle.clone());
        let last = move || async move {
            Body::from_stream(futures_util::stream::once(async move {
                drain.request();
                Ok::<_, io::Error>("last")
            }))
        };
        let next = move || async move {
            seen.store(true, Ordering::Release);
            "unexpected"
        };
        let app = Router::new()
            .route("/", get(last))
            .route("/next", get(next));
        let mut served = Served::under(&lifecycle, app, 4096);
        served
            .send(&format!("{NEXT}GET /next HTTP/1.1\r\nHost: test\r\n\r\n"))
            .await;
        let wire = served.rest().await;
        assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
        assert!(wire.ends_with("\r\nlast\r\n0\r\n\r\n"), "{wire}");
    })
    .await;
}

// C2: nothing behind the answer in flight is routed, whichever thread runs the
// upload's reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_behind_the_answer_in_flight_is_routed_on_several_threads() {
    for _ in 0..100 {
        within(async {
            let reused = Arc::new(AtomicBool::new(false));
            let mut served = Served::new(answers_early("x", 8192, &reused), 512);
            served.send(UPLOAD).await;
            served.read_to("xxx").await;
            served.send(&format!("z{NEXT}")).await;
            served.rest().await;
            assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn idle_connection_gives_one_more_answer_after_notice_and_nothing_further() {
    let ran = Arc::new(AtomicUsize::new(0));
    let seen = ran.clone();
    let route = move || async move {
        seen.fetch_add(1, Ordering::AcqRel);
        "done"
    };
    let mut served = Served::new(Router::new().route("/", get(route)), 4096);
    served.send(NEXT).await;
    served.read_to("done").await;
    served.closing.begin();
    // It stays open through the notice for as long as nothing arrives.
    assert!(
        timeout(Duration::from_secs(60), served.client.read_u8())
            .await
            .is_err()
    );
    served.send(NEXT).await;
    let last = served.read_to("done").await;
    assert!(last.contains("\r\nconnection: close\r\n"), "{last}");
    let _ = served.client.write_all(NEXT.as_bytes()).await;
    assert_eq!(served.rest().await, "");
    assert_eq!(ran.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn drain_marks_the_answer_still_being_handled_for_close() {
    within(async {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (inside, free) = (entered.clone(), release.clone());
        let app = Router::new().route(
            "/",
            get(move || async move {
                inside.notify_one();
                free.notified().await;
                "done"
            }),
        );
        let mut served = Served::new(app, 4096);
        served.send(NEXT).await;
        entered.notified().await;
        served.drain.cancel();
        release.notify_one();
        let wire = served.rest().await;
        assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
        assert_eq!(body_of(&wire), "done");
    })
    .await;
}

// C4: a woken connection that is already over is closed before Hyper reads the
// peer's end of file and fails it.
#[tokio::test]
async fn drain_shuts_down_a_half_sent_request_whose_peer_has_gone_quiet() {
    within(async {
        let app = Router::new().route("/", get(|| async { "done" }));
        let mut served = Served::new(app, 4096);
        served.send("GET / HT").await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        served.drain.cancel();
        served.client.shutdown().await.unwrap();
        assert_eq!(served.rest().await, "");
        assert!(served.flushes.shut_down(), "closed without a shutdown");
    })
    .await;
}

#[tokio::test]
async fn handler_behind_an_answered_request_is_cancelled_by_a_half_close() {
    within(async {
        let entered = Arc::new(Notify::new());
        let inside = entered.clone();
        let wait = move || async move {
            inside.notify_one();
            std::future::pending::<&str>().await
        };
        let app = Router::new()
            .route("/", get(|| async { "done" }))
            .route("/wait", get(wait));
        let mut served = Served::new(app, 4096);
        served
            .send(&format!("{NEXT}GET /wait HTTP/1.1\r\nHost: test\r\n\r\n"))
            .await;
        entered.notified().await;
        served.closing.begin();
        served.client.shutdown().await.unwrap();
        // The second request has no answer yet, so the end of file stands.
        assert!(served.rest().await.ends_with("done"));
    })
    .await;
}

#[tokio::test]
async fn retiring_answer_survives_the_peer_closing_its_write_half() {
    for unclean in [false, true] {
        within(async {
            let release = Arc::new(Notify::new());
            let mut served = Served::new(streams(&release), 4096);
            served.unclean_end.store(unclean, Ordering::Release);
            served.send(NEXT).await;
            served.read_to("\r\n\r\nabc").await;
            served.closing.begin();
            served.client.shutdown().await.unwrap();
            // Turns in which Hyper would read the end of file, were it allowed to.
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            release.notify_one();
            assert_eq!(served.rest().await, "def", "unclean={unclean}");
        })
        .await;
    }
}

// Hyper reads on behind an answer without `Connection: close`, and would answer
// what it finds there with a 400.
#[tokio::test(start_paused = true)]
async fn what_is_sent_behind_a_closing_answer_draws_no_reply() {
    let release = Arc::new(Notify::new());
    let mut served = Served::new(streams(&release), 4096);
    served.send(NEXT).await;
    served.read_to("\r\n\r\nabc").await;
    served.closing.begin();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    served.send("G\0\0\r\n\r\n").await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    release.notify_one();
    assert_eq!(served.rest().await, "def");
}

// Neither the byte nor the end of file behind it is to cut the answer: Hyper
// would take that end for a cut request and fail with the answer half sent.
#[tokio::test(start_paused = true)]
async fn stray_byte_and_half_close_do_not_cut_the_closing_answer() {
    let release = Arc::new(Notify::new());
    let mut served = Served::new(streams(&release), 4096);
    served.send(NEXT).await;
    served.read_to("\r\n\r\nabc").await;
    served.closing.begin();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    served.send("G").await;
    served.client.shutdown().await.unwrap();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    release.notify_one();
    assert_eq!(served.rest().await, "def");
}

#[tokio::test(start_paused = true)]
async fn end_of_file_read_as_the_notice_begins_does_not_cut_the_answer() {
    for unclean in [false, true] {
        let release = Arc::new(Notify::new());
        let mut served = Served::new(streams(&release), 4096);
        served.unclean_end.store(unclean, Ordering::Release);
        served.send(NEXT).await;
        served.read_to("\r\n\r\nabc").await;
        served.notice_at_end.store(true, Ordering::Release);
        served.client.shutdown().await.unwrap();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(served.closing.is_closing());
        release.notify_one();
        assert_eq!(served.rest().await, "def", "unclean={unclean}");
    }
}

// Both arrive before the notice, in the read that gave Hyper the first request,
// so what follows it is in Hyper's buffer already. A notice inside a flush comes
// behind Hyper's last write and before what it does next.
#[tokio::test(start_paused = true)]
async fn bytes_hyper_already_holds_draw_nothing_after_the_closing_answer() {
    let garbled = "G\0\0\r\n\r\n";
    // Hyper answers this one with nothing and fails the connection.
    let preface = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    for in_flush in [false, true] {
        for (behind, vectored) in [(garbled, true), (garbled, false), (preface, true)] {
            let release = Arc::new(Notify::new());
            let mut served = Served::new(streams(&release), 4096);
            if !vectored {
                served.flushes.write_plainly();
            }
            served.send(&format!("{NEXT}{behind}")).await;
            served.read_to("\r\n\r\nabc").await;
            if in_flush {
                served.flushes.notice_at_flush(&served.closing);
            } else {
                served.closing.begin();
            }
            release.notify_one();
            let case = format!("{behind:?}, vectored={vectored}, in_flush={in_flush}");
            assert_eq!(served.rest().await, "def", "{case}");
            assert!(served.flushes.shut_down(), "not shut down: {case}");
        }
    }
}

// A streamed answer that is kept leaves the connection idle again, owing one more
// answer after a notice.
#[tokio::test(start_paused = true)]
async fn connection_idle_behind_a_streamed_answer_still_gives_one_more() {
    let release = Arc::new(Notify::new());
    release.notify_one();
    let app = streams(&release).route("/next", get(|| async { "next" }));
    let mut served = Served::new(app, 4096);
    served.send(NEXT).await;
    served.read_to("\r\n\r\nabcdef").await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    served.closing.begin();
    served
        .send("GET /next HTTP/1.1\r\nHost: test\r\n\r\n")
        .await;
    assert!(served.rest().await.ends_with("next"));
}

// A peer may put a line break behind a body. It starts no request, so nothing is
// waited for behind it.
#[tokio::test(start_paused = true)]
async fn line_break_behind_an_upload_does_not_hold_an_idle_connection() {
    let app = Router::new().route("/", post(|body: String| async move { body }));
    let mut served = Served::new(app, 4096);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\nab\r\n")
        .await;
    served.read_to("\r\n\r\nab").await;
    let started = tokio::time::Instant::now();
    served.retire(Retired::ByDrain);
    served.task.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
}

// An upload its route did not read may still be arriving, so such an idle
// connection is read for a bounded time before drain lets it go.
#[tokio::test(start_paused = true)]
async fn drain_reads_for_five_seconds_behind_an_idle_connection_whose_upload_was_dropped() {
    let app = Router::new().route("/", post(|| async { "ok" }));
    let mut served = Served::new(app, 512);
    served
        .send("POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 1\r\n\r\na")
        .await;
    served.read_to("\r\n\r\nok").await;
    served.retire(Retired::ByDrain);
    // The peer keeps its write half open.
    assert!(
        timeout(Duration::from_secs(4), &mut served.task)
            .await
            .is_err(),
        "closed without reading for the upload"
    );
    timeout(Duration::from_secs(2), served.task)
        .await
        .expect("read for longer than the bound")
        .unwrap();
}

// C5: no timer stands between a finished download and its close.
#[tokio::test(start_paused = true)]
async fn finished_download_is_closed_without_waiting() {
    for by in EITHER {
        // Off a timer tick, so that any sleep at all would show as elapsed time.
        tokio::time::advance(Duration::from_micros(300)).await;
        let release = Arc::new(Notify::new());
        let app = streams(&release).route("/ignored", post(|| async { "ok" }));
        let mut served = Served::new(app, 4096);
        // An earlier route left its upload unread; Hyper read it to its end.
        served
            .send("POST /ignored HTTP/1.1\r\nHost: test\r\nContent-Length: 1\r\n\r\na")
            .await;
        served.read_to("\r\n\r\nok").await;
        served.send(NEXT).await;
        served.read_to("\r\n\r\nabc").await;
        served.retire(by);
        let started = tokio::time::Instant::now();
        release.notify_one();
        assert_eq!(served.rest().await, "def");
        // The peer keeps its write half open and has nothing left to send.
        timeout(Duration::from_secs(1), served.task)
            .await
            .expect("the connection was still held")
            .unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO, "{by:?}");
    }
}
