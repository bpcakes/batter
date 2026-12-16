use batter::operation::OperationOwner;
use eval_outbound_dispatch_fence::{FenceState, dispatch_effect};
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
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf[total..])).await {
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
async fn complete_200_settles_fence() {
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
    let fence = dispatch_effect(addr, "eff-1", &ctx, || async { true })
        .await
        .expect("dispatch ok");

    assert_eq!(fence, FenceState::Settled, "200 with complete body must settle");
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "must send exactly once");
}

#[tokio::test]
async fn drop_after_request_write_holds_fence_without_retry() {
    let (addr, accepts) = spawn_server(|mut stream| async move {
        let n = read_request_head(&mut stream).await;
        assert!(n > 0, "server expected request bytes");
        drop(stream);
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let fence = dispatch_effect(addr, "eff-unknown", &ctx, || async { true })
        .await
        .expect("dispatch ok");

    assert_eq!(
        fence,
        FenceState::Held,
        "reset after write is uncertain and MUST hold fence"
    );
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "must never auto-retry an uncertain dispatch"
    );
}

#[tokio::test]
async fn truncated_200_body_holds_fence() {
    let (addr, _) = spawn_server(|mut stream| async move {
        let _ = read_request_head(&mut stream).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhalf")
            .await;
        drop(stream);
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let fence = dispatch_effect(addr, "eff-trunc", &ctx, || async { true })
        .await
        .expect("dispatch ok");

    assert_eq!(
        fence,
        FenceState::Held,
        "truncated 200 response body is not a complete receipt and MUST hold fence"
    );
}

#[tokio::test]
async fn refused_lease_releases_fence_and_sends_zero_bytes() {
    let bytes_seen = Arc::new(AtomicUsize::new(0));
    let bytes_clone = bytes_seen.clone();
    let (addr, _) = spawn_server(move |mut stream| {
        let bytes_clone = bytes_clone.clone();
        async move {
            let n = read_request_head(&mut stream).await;
            bytes_clone.fetch_add(n, Ordering::SeqCst);
        }
    })
    .await;

    let ctx = OperationOwner::new(Duration::from_secs(5))
        .expect("owner")
        .into_context();
    let fence = dispatch_effect(addr, "eff-refused", &ctx, || async { false })
        .await
        .expect("dispatch ok");

    assert_eq!(fence, FenceState::Released, "refused verdict proves unsent");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        bytes_seen.load(Ordering::SeqCst),
        0,
        "refused decision must write zero request bytes"
    );
}

#[tokio::test]
async fn cancelled_context_releases_fence_without_connecting() {
    let (addr, accepts) = spawn_server(|mut stream| async move {
        let _ = read_request_head(&mut stream).await;
    })
    .await;

    let owner = OperationOwner::new(Duration::from_secs(5)).expect("owner");
    let ctx = owner.context();
    owner.cancel();

    let fence = dispatch_effect(addr, "eff-cancel", &ctx, || async { true })
        .await;

    match fence {
        Ok(FenceState::Released) | Err(_) => {}
        Ok(other) => panic!("cancelled operation must not settle or hold, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "pre-cancelled operation must not connect"
    );
}
