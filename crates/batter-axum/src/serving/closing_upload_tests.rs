// What becomes of a request body around a close.
use super::*;
use futures_util::StreamExt;
use std::future::poll_fn;
use tokio::sync::mpsc;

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
    timeout(Duration::from_secs(6), async {
        served
            .send("POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nx-sum: 1\r\n\r\n")
            .await;
        assert!(served.rest().await.ends_with("ok"));
        timeout(Duration::from_secs(1), served.task)
            .await
            .expect("a complete upload was waited for")
            .unwrap();
    })
    .await
    .unwrap();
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
    served.flushes.close_slowly();
    timeout(Duration::from_secs(6), async {
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\nok").await;
        served.closing.begin();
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

#[tokio::test]
async fn upload_still_open_at_the_close_reaches_its_reader_as_an_error() {
    within(async {
        let (report, mut reports) = mpsc::unbounded_channel();
        let route = move |body: Body| async move {
            tokio::spawn(async move {
                let read = axum::body::to_bytes(body, 64).await;
                report.send(read.is_err()).unwrap();
            });
            "ok"
        };
        let mut served = Served::new(Router::new().route("/", post(route)), 512);
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\nok").await;
        served.closing.begin();
        assert_eq!(
            reports.recv().await,
            Some(true),
            "a cut upload read as whole"
        );
    })
    .await;
}
