// The server under test over an in-memory stream, with the moments its
// transport can be stopped at.
use super::*;
use atomic_waker::AtomicWaker;
use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex, join, split};

// The server's read half. Notice begins inside the read that hands Hyper a `z`,
// before its dispatcher can yield. A `y` and the peer's end of file are reported.
pub(super) struct Peer {
    read: ReadHalf<DuplexStream>,
    pub(super) closing: HttpClosing,
    pub(super) marked: Arc<Notify>,
    pub(super) ended: Arc<Notify>,
}

impl AsyncRead for Peer {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = buf.filled().len();
        let result = Pin::new(&mut self.read).poll_read(cx, buf);
        if buf.filled()[start..].starts_with(b"z") {
            self.closing.begin();
        }
        if buf.filled()[start..].starts_with(b"y") {
            self.marked.notify_one();
        }
        if result.is_ready() && buf.filled().len() == start {
            self.ended.notify_one();
        }
        result
    }
}

// The server's write half. While held, what it wrote is not yet flushed.
pub(super) struct Outgoing {
    write: WriteHalf<DuplexStream>,
    pub(super) flushes: Flushes,
}

#[derive(Clone, Default)]
pub(super) struct Flushes(Arc<Flushing>);

#[derive(Default)]
struct Flushing {
    held: AtomicBool,
    waker: AtomicWaker,
    slow_close: AtomicBool,
}

impl Flushes {
    pub(super) fn hold(&self) {
        self.0.held.store(true, Ordering::Release);
    }

    pub(super) fn release(&self) {
        self.0.held.store(false, Ordering::Release);
        self.0.waker.wake();
    }

    // The next shutdown waits one turn, so that other tasks run meanwhile.
    pub(super) fn close_slowly(&self) {
        self.0.slow_close.store(true, Ordering::Release);
    }
}

impl AsyncWrite for Outgoing {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.write).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.write).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.write.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.flushes.0.waker.register(cx.waker());
        if self.flushes.0.held.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        Pin::new(&mut self.write).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.flushes.0.slow_close.swap(false, Ordering::AcqRel) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Pin::new(&mut self.write).poll_shutdown(cx)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Retired {
    ByNotice,
    ByDrain,
}

pub(super) const EITHER: [Retired; 2] = [Retired::ByNotice, Retired::ByDrain];

pub(super) struct Served {
    pub(super) client: DuplexStream,
    pub(super) closing: HttpClosing,
    pub(super) drain: CancellationToken,
    pub(super) marked: Arc<Notify>,
    pub(super) ended: Arc<Notify>,
    pub(super) flushes: Flushes,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl Served {
    // `held` is how many bytes the transport takes before its reader must read.
    pub(super) fn new(app: Router, held: usize) -> Self {
        let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
        Self::under(&lifecycle, app, held)
    }

    pub(super) fn under(lifecycle: &ShutdownHandle, app: Router, held: usize) -> Self {
        let (client, server) = duplex(held);
        let (read, write) = split(server);
        let closing = HttpClosing::default();
        let drain = CancellationToken::new();
        let marked = Arc::new(Notify::new());
        let ended = Arc::new(Notify::new());
        let peer = Peer {
            read,
            closing: closing.clone(),
            marked: marked.clone(),
            ended: ended.clone(),
        };
        let flushes = Flushes::default();
        let outgoing = Outgoing {
            write,
            flushes: flushes.clone(),
        };
        let io = ForcedCloseIo::new(join(peer, outgoing), Gate::new(), Default::default());
        let app = app.layer(middleware::from_fn(crate::low_level::operational_http));
        let exchanges = Exchanges::new(closing.clone(), drain.clone(), lifecycle.signal());
        let task = tokio::spawn(answer(io, (), app, exchanges));
        Self {
            client,
            closing,
            drain,
            marked,
            ended,
            flushes,
            task,
        }
    }

    pub(super) fn retire(&self, by: Retired) {
        match by {
            Retired::ByNotice => self.closing.begin(),
            Retired::ByDrain => self.drain.cancel(),
        }
    }

    pub(super) async fn send(&mut self, bytes: &str) {
        self.client.write_all(bytes.as_bytes()).await.unwrap();
    }

    pub(super) async fn read_to(&mut self, end: &str) -> String {
        let mut wire = Vec::new();
        while !wire.ends_with(end.as_bytes()) {
            wire.push(self.client.read_u8().await.unwrap());
        }
        String::from_utf8(wire).unwrap()
    }

    pub(super) async fn rest(&mut self) -> String {
        let mut wire = String::new();
        self.client.read_to_string(&mut wire).await.unwrap();
        wire
    }
}

// Answers without reading the upload, which a background task goes on reading.
pub(super) fn answers_early(answer: &'static str, reps: usize, reused: &Arc<AtomicBool>) -> Router {
    let seen = reused.clone();
    Router::new().route(
        "/",
        post(move |body: Body| async move {
            tokio::spawn(axum::body::to_bytes(body, 2));
            answer.repeat(reps)
        })
        .get(move || async move {
            seen.store(true, Ordering::Release);
            "unexpected"
        }),
    )
}

pub(super) const UPLOAD: &str = "POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\na";
pub(super) const NEXT: &str = "GET / HTTP/1.1\r\nHost: test\r\n\r\n";

pub(super) async fn within<T>(test: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(5), test).await.unwrap()
}

pub(super) fn body_of(wire: &str) -> &str {
    wire.split_once("\r\n\r\n").unwrap().1
}

// A route that streams `abc`, waits for `release`, then ends with `def`.
pub(super) fn streams(release: &Arc<Notify>) -> Router {
    let release = release.clone();
    Router::new().route(
        "/",
        get(move || async move {
            let parts = futures_util::stream::unfold(0, move |part| {
                let release = release.clone();
                async move {
                    match part {
                        0 => Some((Ok::<_, io::Error>("abc"), 1)),
                        1 => {
                            release.notified().await;
                            Some((Ok("def"), 2))
                        }
                        _ => None,
                    }
                }
            });
            ([("content-length", "6")], Body::from_stream(parts))
        }),
    )
}
