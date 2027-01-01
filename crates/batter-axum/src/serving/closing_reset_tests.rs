// How the server closes its transport, over a real socket: one closed while its
// peer still writes is reset, which an in-memory stream does not show.
use super::*;
use std::sync::Arc;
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
async fn over_tcp(
    app: Router,
    closing: &HttpClosing,
) -> (TcpStream, Arc<Notify>, tokio::task::JoinHandle<()>) {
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
    let exchange = Exchange::new(
        closing.clone(),
        CancellationToken::new(),
        lifecycle.signal(),
    );
    let served = tokio::spawn(answer(io, (), app, exchange));
    (client.unwrap(), done, served)
}

const PARTIAL: &[u8] = b"POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 8388608\r\n\r\na";

const UPLOADED: usize = 8 * 1024 * 1024;

// Sends the rest of the upload after the server closed, then reads what is left.
async fn resume(mut client: TcpStream, mut wire: Vec<u8>) {
    client.write_all(&vec![b'b'; UPLOADED - 1]).await.unwrap();
    client.read_to_end(&mut wire).await.unwrap();
    let head = wire.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
    assert_eq!(wire.len() - head - 4, ANSWER);
}

#[tokio::test]
async fn large_upload_resumed_after_the_close_is_read_and_does_not_cut_the_answer() {
    within(async {
        let app = Router::new().route("/", post(|| async { "x".repeat(ANSWER) }));
        let closing = HttpClosing::default();
        closing.begin();
        let (mut client, done, _) = over_tcp(app, &closing).await;
        client.write_all(PARTIAL).await.unwrap();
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
        let (mut client, done, _) = over_tcp(streams(&release), &closing).await;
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

// A retiring connection hides its peer's end of file, not a reset: the answer
// it is sending has nobody left to reach.
#[tokio::test]
async fn reset_by_the_peer_of_a_retiring_connection_ends_it() {
    within(async {
        let never = Arc::new(Notify::new());
        let closing = HttpClosing::default();
        let (mut client, _, served) = over_tcp(streams(&never), &closing).await;
        client.write_all(NEXT.as_bytes()).await.unwrap();
        let mut wire = Vec::new();
        while !wire.ends_with(b"\r\n\r\nabc") {
            wire.push(client.read_u8().await.unwrap());
        }
        closing.begin();
        // Turns in which the server takes the notice.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        client.set_zero_linger().unwrap();
        drop(client);
        served.await.unwrap();
    })
    .await;
}

// Behind a request a peer may put a line break, here split over two packets. The
// server reads on behind the first half: closing on it would let the second
// reset an answer the peer has yet to take.
#[tokio::test]
async fn line_break_split_over_two_packets_does_not_cut_the_answer() {
    within(async {
        let app = Router::new().route("/", get(|| async { "x".repeat(ANSWER) }));
        let closing = HttpClosing::default();
        closing.begin();
        let (mut client, done, _) = over_tcp(app, &closing).await;
        let first_half = format!("{NEXT}\r");
        client.write_all(first_half.as_bytes()).await.unwrap();
        done.notified().await;
        // Turns in which a server with nothing to wait for lets the socket go.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        client.write_all(b"\n").await.unwrap();
        let mut wire = Vec::new();
        client.read_to_end(&mut wire).await.unwrap();
        let head = wire.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
        assert_eq!(wire.len() - head - 4, ANSWER);
    })
    .await;
}
