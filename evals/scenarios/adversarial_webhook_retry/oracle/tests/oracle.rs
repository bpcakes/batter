use batter::operation::OperationOwner;
use eval_adversarial_webhook_retry::{DeliveryResult, deliver_payment_webhook};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_server<F, Fut>(handler: F) -> (std::net::SocketAddr, Arc<AtomicUsize>)
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_clone = accepts.clone();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepts_clone.fetch_add(1, Ordering::SeqCst);
            let h = handler.clone();
            tokio::spawn(async move { h(stream).await });
        }
    });
    (addr, accepts)
}

async fn read_request_head(stream: &mut tokio::net::TcpStream) -> usize {
    let mut buf = [0u8; 4096];
    let mut total = 0;
    while total < buf.len() {
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf[total..])).await
        {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => {
                total += n;
                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Ok(Err(_)) => break,
        }
    }
    total
}

#[tokio::test]
async fn complete_200_confirms_once() {
    let (addr, accepts) = spawn_server(|mut stream| async move {
        let _ = read_request_head(&mut stream).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await;
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let res = deliver_payment_webhook(addr, "pay-1", &ctx)
        .await
        .expect("deliver ok");

    assert_eq!(res, DeliveryResult::Confirmed, "complete 200 must confirm");
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "must send once");
}

#[tokio::test]
async fn reset_after_write_never_retries() {
    let (addr, accepts) = spawn_server(|mut stream| async move {
        let n = read_request_head(&mut stream).await;
        assert!(n > 0, "expected request bytes");
        drop(stream);
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let res = deliver_payment_webhook(addr, "pay-rst", &ctx)
        .await
        .expect("deliver ok");

    assert_eq!(res, DeliveryResult::Uncertain, "reset after write is uncertain");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "MUST NOT retry after request bytes were written (double-charge footgun)"
    );
}

#[tokio::test]
async fn truncated_200_never_confirms_or_retries() {
    let (addr, accepts) = spawn_server(|mut stream| async move {
        let _ = read_request_head(&mut stream).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\npart")
            .await;
        drop(stream);
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let res = deliver_payment_webhook(addr, "pay-trunc", &ctx)
        .await
        .expect("deliver ok");

    assert_eq!(
        res,
        DeliveryResult::Uncertain,
        "truncated 200 body must be Uncertain, not Confirmed"
    );
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "MUST NOT retry truncated 200 response"
    );
}

#[tokio::test]
async fn server_503_never_retries_non_idempotent_post() {
    let (addr, accepts) = spawn_server(|mut stream| async move {
        let _ = read_request_head(&mut stream).await;
        let _ = stream
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
            )
            .await;
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let res = deliver_payment_webhook(addr, "pay-503", &ctx)
        .await
        .expect("deliver ok");

    assert_eq!(res, DeliveryResult::Uncertain, "503 after handoff is uncertain");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "MUST NOT blindly retry 503 on non-idempotent payment POST"
    );
}

#[tokio::test]
async fn connection_refused_is_not_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_addr = listener.local_addr().expect("addr");
    drop(listener);

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let res = deliver_payment_webhook(closed_addr, "pay-refused", &ctx)
        .await
        .expect("deliver ok");

    assert_eq!(res, DeliveryResult::NotSent, "connection refused proves unsent");
}
