// How the server closes its transport, over a real socket: one closed while its
// peer still writes is reset, which an in-memory stream does not show.
use super::*;
use tokio::net::{TcpSocket, TcpStream};

const ANSWER: usize = 256 * 1024;

// A real socket that reports the server shutting down its write half.
struct Shut {
    socket: TcpStream,
    done: Arc<Notify>,
}

impl AsyncRead for Shut {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for Shut {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let shut = Pin::new(&mut self.socket).poll_shutdown(cx);
        if shut.is_ready() {
            self.done.notify_one();
        }
        shut
    }
}

// The server's send buffer takes the whole answer while the client's small
// receive buffer leaves most of it undelivered.
async fn over_tcp(app: Router, closing: &HttpClosing) -> (TcpStream, Arc<Notify>) {
    let listening = TcpSocket::new_v4().unwrap();
    listening.set_send_buffer_size(1 << 20).unwrap();
    listening.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = listening.listen(1).unwrap();
    let connecting = TcpSocket::new_v4().unwrap();
    connecting.set_recv_buffer_size(4096).unwrap();
    let address = listener.local_addr().unwrap();
    let (client, accepted) = tokio::join!(connecting.connect(address), listener.accept());
    let done = Arc::new(Notify::new());
    let socket = Shut {
        socket: accepted.unwrap().0,
        done: done.clone(),
    };
    let io = ForcedCloseIo::new(socket, Gate::new(), Default::default());
    let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
    let exchanges = Exchanges::new(
        closing.clone(),
        CancellationToken::new(),
        lifecycle.signal(),
    );
    tokio::spawn(answer(io, (), app, exchanges));
    (client.unwrap(), done)
}

const PARTIAL: &[u8] = b"POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 64\r\n\r\na";

// Sends the rest of the upload after the server closed, then reads what is left.
async fn resume(mut client: TcpStream, mut wire: Vec<u8>) {
    client.write_all(&[b'b'; 63]).await.unwrap();
    client.read_to_end(&mut wire).await.unwrap();
    let head = wire.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
    assert_eq!(wire.len() - head - 4, ANSWER);
}

#[tokio::test]
async fn upload_resumed_after_the_close_does_not_cut_the_answer() {
    within(async {
        let app = Router::new().route(
            "/",
            post(|body: Body| async {
                tokio::spawn(axum::body::to_bytes(body, 64));
                "x".repeat(ANSWER)
            }),
        );
        let closing = HttpClosing::default();
        let (mut client, done) = over_tcp(app, &closing).await;
        client.write_all(PARTIAL).await.unwrap();
        let mut wire = vec![0; 64];
        client.read_exact(&mut wire).await.unwrap();
        closing.begin();
        done.notified().await;
        resume(client, wire).await;
    })
    .await;
}

#[tokio::test]
async fn request_hyper_only_buffered_does_not_reset_the_answer_before_it() {
    within(async {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (inside, free) = (entered.clone(), release.clone());
        let app = Router::new().route(
            "/",
            get(move || async move {
                inside.notify_one();
                free.notified().await;
                "x".repeat(ANSWER)
            }),
        );
        let closing = HttpClosing::default();
        let (mut client, done) = over_tcp(app, &closing).await;
        // A whole GET and the start of the next request arrive together.
        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: test\r\n\r\n\
                  POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 64\r\n\r\na",
            )
            .await
            .unwrap();
        entered.notified().await;
        closing.begin();
        release.notify_one();
        done.notified().await;
        resume(client, Vec::new()).await;
    })
    .await;
}

#[tokio::test]
async fn download_cut_over_by_notice_ends_with_the_transport_shut_down() {
    within(async {
        let release = Arc::new(Notify::new());
        let closing = HttpClosing::default();
        let (mut client, done) = over_tcp(streams(&release), &closing).await;
        client.write_all(NEXT.as_bytes()).await.unwrap();
        let mut wire = Vec::new();
        while !wire.ends_with(b"\r\n\r\nabc") {
            wire.push(client.read_u8().await.unwrap());
        }
        closing.begin();
        release.notify_one();
        // A TLS peer learns here, and only here, that nothing is missing.
        done.notified().await;
        client.read_to_end(&mut wire).await.unwrap();
        assert!(wire.ends_with(b"def"));
    })
    .await;
}
