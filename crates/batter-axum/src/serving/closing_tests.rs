use super::*;
use crate::serving::forced_close::Gate;
use axum::{
    middleware,
    routing::{get, post},
};
use std::{
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf, ReadHalf, duplex, join, split,
};
use tokio::time::timeout;

// Fire inside the read handing Hyper the last POST byte, before its
// dispatcher can yield to the shutdown select.
struct Upload(ReadHalf<DuplexStream>, HttpClosing);

impl AsyncRead for Upload {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let start = buf.filled().len();
        let result = Pin::new(&mut self.0).poll_read(cx, buf);
        if buf.filled()[start..].starts_with(b"z") {
            self.1.begin();
        }
        result
    }
}

fn connect(app: Router, closing: &HttpClosing) -> DuplexStream {
    let (client, server) = duplex(512);
    let (read, write) = split(server);
    let io = ForcedCloseIo::new(
        join(Upload(read, closing.clone()), write),
        Gate::new(),
        Connections::new().transport(),
    );
    let app = app.layer(middleware::from_fn(crate::low_level::operational_http));
    tokio::spawn(answer(
        io,
        (),
        app,
        closing.clone(),
        CancellationToken::new(),
    ));
    client
}

async fn first_block(client: &mut DuplexStream) -> Vec<u8> {
    let mut block = vec![0; 512];
    client.read_exact(&mut block).await.unwrap();
    assert!(block.starts_with(b"HTTP/1.1 200 "));
    assert!(block.ends_with(b"xxx"));
    block
}

async fn upload(finish: bool) {
    let closing = HttpClosing::default();
    let reused = Arc::new(AtomicBool::new(false));
    let seen = reused.clone();
    let app = Router::new().route(
        "/",
        post(|body: Body| async move {
            tokio::spawn(axum::body::to_bytes(body, 2));
            "x".repeat(8192)
        })
        .get(move || async move {
            seen.store(true, Ordering::Release);
            "unexpected"
        }),
    );
    let mut client = connect(app, &closing);
    client
        .write_all(b"POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\na")
        .await
        .unwrap();
    let mut wire = first_block(&mut client).await;
    if finish {
        client
            .write_all(b"zGET / HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
    } else {
        closing.begin();
    }
    client.read_to_end(&mut wire).await.unwrap();
    assert!(closing.is_closing());
    assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
    assert_eq!(
        String::from_utf8(wire)
            .unwrap()
            .split_once("\r\n\r\n")
            .unwrap()
            .1,
        "x".repeat(8192)
    );
}

#[tokio::test]
async fn notice_in_final_upload_read_blocks_pipelined_dispatch() {
    timeout(Duration::from_secs(5), upload(true)).await.unwrap();
}

#[tokio::test]
async fn flushed_answer_retires_even_with_a_paused_background_upload() {
    timeout(Duration::from_secs(5), upload(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn upgrade_offer_cannot_enter_a_backpressured_download() {
    timeout(Duration::from_secs(5), async {
        let closing = HttpClosing::default();
        let ran = Arc::new(AtomicBool::new(false));
        let seen = ran.clone();
        let app = Router::new().route(
            "/",
            get(move || async move {
                seen.store(true, Ordering::Release);
                ([(CONNECTION, "close")], "x".repeat(8192))
            }),
        );
        let mut client = connect(app, &closing);
        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: test\r\nConnection: Upgrade\r\nUpgrade: raw\r\n\r\n",
            )
            .await
            .unwrap();
        let mut wire = String::new();
        client.read_to_string(&mut wire).await.unwrap();
        assert!(
            wire.starts_with("HTTP/1.1 501 "),
            "{}",
            wire.lines().next().unwrap()
        );
        assert!(!ran.load(Ordering::Acquire));
    })
    .await
    .unwrap();
}
