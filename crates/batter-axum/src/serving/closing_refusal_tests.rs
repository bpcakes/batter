// Protocol switches: refused before any route, and the refusal sent whole.
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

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

// Before 1.13, Hyper leaves such a connection by its upgrade exit, with or
// without what it still has to write.
#[tokio::test(start_paused = true)]
async fn refusal_of_a_malformed_offer_arrives_whole() {
    for by in [None, Some(Retired::ByNotice), Some(Retired::ByDrain)] {
        let app = Router::new().route("/", post(|| async { "ran" }));
        let mut served = Served::new(app, 64);
        served
            .send("POST / HTTP/1.1\r\nHost: t\r\nUpgrade: raw\r\n")
            .await;
        served
            .send("Transfer-Encoding: chunked\r\n\r\nZZ\r\n")
            .await;
        let mut wire = served.read_to("HTTP/1.1 501 ").await;
        if let Some(by) = by {
            served.retire(by);
        }
        let _ = timeout(
            Duration::from_secs(30),
            served.client.read_to_string(&mut wire),
        )
        .await;
        assert!(wire.ends_with("\r\n\r\n"), "{by:?} cut short: {wire:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn refused_offer_without_a_body_is_closed_without_waiting() {
    let app = Router::new().route("/", get(|| async { "ran" }));
    let mut served = Served::new(app, 4096);
    let started = tokio::time::Instant::now();
    served
        .send("GET / HTTP/1.1\r\nHost: test\r\nConnection: Upgrade\r\nUpgrade: raw\r\n\r\n")
        .await;
    assert!(served.rest().await.starts_with("HTTP/1.1 501 "));
    served.task.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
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
