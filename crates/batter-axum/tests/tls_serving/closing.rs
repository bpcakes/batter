use super::support::{self, TlsListener, WAIT};
use axum::{
    body::{Body, Bytes},
    routing::get,
    serve::Listener,
};
use batter_axum::{
    GuardedRouter, HttpBoundary, HttpClosing, RequestPolicy, ResponseConstructionBudget,
};
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{ShutdownBudget, Supervisor},
    operation::OperationOwner,
    startup::Startup,
};
use futures_util::{StreamExt, stream};
use std::{
    convert::Infallible,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::Notify,
    time::timeout,
};
use tokio_rustls::{client, server};

type Session = server::TlsStream<TcpStream>;

// Reports the read that finds the peer's side of the stream over.
struct Watched {
    inner: TlsListener,
    ended: Arc<Notify>,
}

struct Reads {
    io: Session,
    ended: Arc<Notify>,
}

impl Listener for Watched {
    type Io = Reads;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, address) = self.inner.accept().await;
        let ended = self.ended.clone();
        (Reads { io, ended }, address)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

impl AsyncRead for Reads {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let filled = buf.filled().len();
        let read = Pin::new(&mut self.io).poll_read(cx, buf);
        match &read {
            Poll::Ready(Ok(())) if buf.filled().len() > filled => {}
            Poll::Ready(_) => self.ended.notify_one(),
            Poll::Pending => {}
        }
        read
    }
}

impl AsyncWrite for Reads {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

// Starts a download over TLS, which sends `last` once `release` is notified, and
// hands `rest` the connection when `first` has arrived.
async fn downloading<F: Future<Output = ()>>(
    rest: impl FnOnce(client::TlsStream<TcpStream>, HttpClosing, Arc<Notify>, Arc<Notify>) -> F,
) {
    let (server_config, client_config) = support::certificates();
    let cleanup = CleanupBudget::new(WAIT, WAIT, WAIT).unwrap();
    let mut supervisor = Supervisor::new(ShutdownBudget::new(WAIT, WAIT, WAIT, cleanup).unwrap());
    let handle = supervisor.handle();
    let release = Arc::new(Notify::new());
    let held = release.clone();
    let download = get(move || {
        let held = held.clone();
        async move {
            let first = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"first")) });
            let last = stream::once(async move {
                held.notified().await;
                Ok(Bytes::from_static(b"last"))
            });
            Body::from_stream(first.chain(last))
        }
    });
    let app = HttpBoundary::new(RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(WAIT).unwrap(),
    ))
    .assemble(GuardedRouter::new().route("/download", download))
    .await
    .unwrap();
    let (inner, _observations) = TlsListener::bind(server_config).await;
    let address = inner.address();
    let ended = Arc::new(Notify::new());
    let listener = Watched {
        inner,
        ended: ended.clone(),
    };
    let closing = HttpClosing::default();
    app.register_http1_with_connect_info_in(&mut supervisor, "http", listener, closing.clone())
        .unwrap();
    let running = Startup::scoped(
        supervisor,
        OperationOwner::new(WAIT).unwrap().into_context(),
        cleanup,
        |_scope| Box::pin(async { Ok::<_, std::io::Error>(()) }),
    )
    .start()
    .finish()
    .await
    .unwrap();
    running.status().wait_ready().await.unwrap();

    timeout(WAIT, async {
        let mut client = support::connect(&client_config, address).await;
        client
            .write_all(b"GET /download HTTP/1.1\r\nHost: listener.test\r\n\r\n")
            .await
            .unwrap();
        let mut wire = Vec::new();
        while !wire.windows(5).any(|bytes| bytes == b"first") {
            assert_ne!(client.read_buf(&mut wire).await.unwrap(), 0);
        }
        rest(client, closing, release, ended).await;
    })
    .await
    .expect("the connection was not closed");

    handle.request();
    let report = running.wait().await.unwrap();
    assert!(report.is_success(), "{report:?}");
}

// Reading to the end fails on a session that ends without `close_notify`.
async fn reads_the_rest(client: &mut client::TlsStream<TcpStream>) {
    let mut wire = Vec::new();
    client.read_to_end(&mut wire).await.unwrap();
    assert!(wire.ends_with(b"\r\nlast\r\n0\r\n\r\n"), "{wire:?}");
}

// The download's headers have left before the notice, so nothing but the end of
// the TLS session tells this peer that the connection is over and nothing is cut.
#[tokio::test]
async fn download_cut_over_by_notice_arrives_whole_and_ends_the_tls_session() {
    downloading(|mut client, closing, release, _ended| async move {
        closing.begin();
        release.notify_one();
        reads_the_rest(&mut client).await;
    })
    .await;
}

#[tokio::test]
async fn download_survives_a_peer_that_half_closes_without_close_notify() {
    downloading(|mut client, closing, release, ended| async move {
        closing.begin();
        client.get_mut().0.shutdown().await.unwrap();
        ended.notified().await;
        release.notify_one();
        reads_the_rest(&mut client).await;
    })
    .await;
}
