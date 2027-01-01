use super::*;
use crate::serving::forced_close::Gate;
use axum::{
    middleware,
    routing::{get, post},
};
use batter_core::lifecycle::ShutdownHandle;
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;
use tokio::time::timeout;

#[path = "closing_harness.rs"]
mod harness;
use harness::*;

#[path = "closing_reset_tests.rs"]
mod reset;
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
async fn notice_in_final_upload_read_after_the_answer_left_blocks_pipelined_dispatch() {
    within(async {
        let reused = Arc::new(AtomicBool::new(false));
        let mut served = Served::new(answers_early("ok", 1, &reused), 512);
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\nok").await;
        served.send(&format!("z{NEXT}")).await;
        assert_eq!(served.rest().await, "");
        assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn pipelined_request_hyper_has_not_started_is_not_taken_after_notice() {
    let reused = Arc::new(AtomicBool::new(false));
    let mut served = Served::new(answers_early("x", 8192, &reused), 512);
    timeout(Duration::from_secs(60), async {
        served.send(UPLOAD).await;
        let mut wire = served.read_to("xxx").await;
        served.send(&format!("y{NEXT}")).await;
        // Hyper has asked for the GET's answer and cannot write it yet.
        served.marked.notified().await;
        served.closing.begin();
        wire.push_str(&served.rest().await);
        assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
        assert_eq!(body_of(&wire), "x".repeat(8192));
        // A peer that pipelines may send more, so its bytes are still read,
        // for five seconds at most.
        assert!(
            timeout(Duration::from_secs(1), &mut served.task)
                .await
                .is_err()
        );
        timeout(Duration::from_secs(5), served.task)
            .await
            .expect("read for longer than the bound")
            .unwrap();
    })
    .await
    .expect("the connection was still held");
}

#[tokio::test]
async fn pipelined_request_first_polled_after_notice_is_not_taken() {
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

#[test]
fn drain_or_a_turned_away_request_finishes_what_notice_leaves_open() {
    let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
    let (quiet, stopped) = (CancellationToken::new(), CancellationToken::new());
    stopped.cancel();
    let noticed = HttpClosing::default();
    noticed.begin();
    let idle = |drain: &CancellationToken| {
        Exchanges::new(noticed.clone(), drain.clone(), lifecycle.signal())
    };
    // A notice keeps an idle connection for one more request.
    assert!(!idle(&quiet).is_finished());
    // Once a request was turned away it closes, whatever else has since ended.
    let turned_away = idle(&quiet);
    turned_away.close_once_done();
    assert!(turned_away.is_finished());
    assert!(idle(&stopped).is_finished());
    lifecycle.request();
    assert!(idle(&quiet).is_finished());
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

#[tokio::test]
async fn answer_being_sent_goes_out_whole_and_closes_despite_a_paused_upload() {
    for by in EITHER {
        within(async {
            let reused = Arc::default();
            let mut served = Served::new(answers_early("x", 8192, &reused), 512);
            served.send(UPLOAD).await;
            let mut wire = served.read_to("xxx").await;
            served.retire(by);
            wire.push_str(&served.rest().await);
            assert_eq!(body_of(&wire), "x".repeat(8192));
        })
        .await;
    }
}

#[tokio::test]
async fn delivered_answer_with_a_paused_upload_closes_on_notice_and_on_drain() {
    for by in EITHER {
        within(async {
            let reused = Arc::default();
            let mut served = Served::new(answers_early("ok", 1, &reused), 512);
            served.send(UPLOAD).await;
            let wire = served.read_to("\r\n\r\nok").await;
            assert!(!wire.contains("connection: close"));
            served.retire(by);
            assert_eq!(served.rest().await, "");
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn retired_connection_lets_go_of_a_peer_that_never_closes() {
    let reused = Arc::default();
    let mut served = Served::new(answers_early("ok", 1, &reused), 512);
    served.send(UPLOAD).await;
    served.read_to("\r\n\r\nok").await;
    served.closing.begin();
    // The peer keeps its half open and sends nothing more.
    timeout(Duration::from_secs(6), async {
        assert_eq!(served.rest().await, "");
        served.task.await.unwrap();
    })
    .await
    .expect("the connection was still held");
}

#[tokio::test]
async fn upgrade_offer_is_refused_before_its_route_runs() {
    for offer in [
        "GET / HTTP/1.1\r\nHost: test\r\nConnection: Upgrade\r\nUpgrade: raw\r\n\r\n",
        "CONNECT test:443 HTTP/1.1\r\nHost: test:443\r\n\r\n",
        "CONNECT test:443 HTTP/1.0\r\nHost: test:443\r\nUpgrade: raw\r\n\r\n",
    ] {
        within(async {
            let ran = Arc::new(AtomicBool::new(false));
            let seen = ran.clone();
            let route = move || async move {
                seen.store(true, Ordering::Release);
                "ran"
            };
            let app = Router::new().route("/", get(route.clone())).fallback(route);
            let mut served = Served::new(app, 4096);
            served.send(offer).await;
            let wire = served.rest().await;
            assert_eq!(wire.split(' ').nth(1), Some("501"), "{wire}");
            assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
            assert!(wire.contains("\r\nx-request-id: "), "{wire}");
            assert!(!ran.load(Ordering::Acquire), "the route of {offer} ran");
        })
        .await;
    }
}

#[tokio::test]
async fn refused_offer_is_sent_whole_although_its_body_arrives_meanwhile() {
    for by in EITHER {
        within(async {
            let app = Router::new().route("/", post(|| async { "ran" }));
            let mut served = Served::new(app, 64);
            served
                .send("POST / HTTP/1.1\r\nHost: test\r\nUpgrade: raw\r\nContent-Length: 9\r\n\r\n")
                .await;
            let mut wire = served.read_to("HTTP/1.1 501 ").await;
            served.retire(by);
            // The whole body arrives while most of the refusal is still unsent.
            served.send("123456789").await;
            wire.push_str(&served.rest().await);
            assert!(wire.ends_with("\r\n\r\n"), "cut short: {wire:?}");
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn body_still_to_come_after_a_refusal_or_a_given_up_upload_is_read_after_the_close() {
    // A refused offer, and an upload its route gives up before answering.
    let given_up = || async move {
        tokio::task::yield_now().await;
        "done"
    };
    for (headers, status) in [("Upgrade: raw\r\n", "HTTP/1.1 501 "), ("", "HTTP/1.1 200 ")] {
        let app = Router::new().route("/", post(given_up));
        let mut served = Served::new(app, 4096);
        served.closing.begin();
        timeout(Duration::from_secs(6), async {
            served
                .send(&format!(
                    "POST / HTTP/1.1\r\nHost: test\r\n{headers}Content-Length: 9\r\n\r\n"
                ))
                .await;
            assert!(served.rest().await.starts_with(status));
            // None of the body had arrived, so the connection still reads for it.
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
}

#[tokio::test(start_paused = true)]
async fn bytes_that_arrived_after_hyper_stopped_reading_are_read_after_the_close() {
    let app = Router::new().route("/", get(|| async { StatusCode::SWITCHING_PROTOCOLS }));
    let mut served = Served::new(app, 64);
    timeout(Duration::from_secs(6), async {
        served.send(NEXT).await;
        served.read_to("HTTP/1.1 501 ").await;
        // The refusal holds Hyper off its reads, so these stay in the socket.
        served.send(NEXT).await;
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
    within(async {
        let release = Arc::new(Notify::new());
        let mut served = Served::new(streams(&release), 4096);
        served.send(NEXT).await;
        served.read_to("\r\n\r\nabc").await;
        served.closing.begin();
        served.client.shutdown().await.unwrap();
        // The server has read the end of file before the rest exists.
        served.ended.notified().await;
        release.notify_one();
        assert_eq!(served.rest().await, "def");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn drained_download_is_let_go_without_waiting_for_the_peer() {
    let release = Arc::new(Notify::new());
    let mut served = Served::new(streams(&release), 4096);
    timeout(Duration::from_secs(60), async {
        served.send(NEXT).await;
        served.read_to("\r\n\r\nabc").await;
        served.drain.cancel();
        release.notify_one();
        assert_eq!(served.rest().await, "def");
        // The peer keeps its write half open and has nothing left to send.
        timeout(Duration::from_secs(1), served.task)
            .await
            .expect("drain was held")
            .unwrap();
    })
    .await
    .unwrap();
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

#[tokio::test]
async fn retiring_connection_still_learns_that_an_upload_was_cut_short() {
    within(async {
        let echo = Router::new().route(
            "/",
            post(|body: Body| async { Body::from_stream(body.into_data_stream()) }),
        );
        let mut served = Served::new(echo, 4096);
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\n1\r\na\r\n").await;
        served.closing.begin();
        served.client.shutdown().await.unwrap();
        // No last chunk: the answer must not claim the echoed upload is whole.
        assert_eq!(served.rest().await, "");
    })
    .await;
}
