// The server under test over an in-memory stream, with the moments its
// transport can be stopped at.
use super::*;
use atomic_waker::AtomicWaker;
use futures_util::StreamExt;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex, join, split};

// The server's read half. Notice begins inside the read that hands Hyper a `z`,
// before its dispatcher can yield, or inside the read that finds the end of file
// once `notice_at_end` is set. Once `ended` is set, every read finds the end of
// file, as behind a half-close. A `y` is reported. With `unclean_end` set the end
// of file comes as TLS reports one without `close_notify`. With `drain_at_break`
// set, drain begins inside a read that starts with a line break.
pub(super) struct Peer {
    read: ReadHalf<DuplexStream>,
    pub(super) closing: HttpClosing,
    pub(super) marked: Arc<Notify>,
    notice_at_end: Arc<AtomicBool>,
    unclean_end: Arc<AtomicBool>,
    drain: CancellationToken,
    drain_at_break: Arc<AtomicBool>,
    taken: Arc<AtomicUsize>,
    ended: Arc<AtomicBool>,
}

impl AsyncRead for Peer {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = buf.filled().len();
        let result = if self.ended.load(Ordering::Acquire) {
            Poll::Ready(Ok(()))
        } else {
            Pin::new(&mut self.read).poll_read(cx, buf)
        };
        self.taken
            .fetch_add(buf.filled().len() - start, Ordering::AcqRel);
        let ended = matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() == start;
        if ended && self.notice_at_end.load(Ordering::Acquire) {
            self.closing.begin();
        }
        if buf.filled()[start..].starts_with(b"z") {
            self.closing.begin();
        }
        if self.drain_at_break.load(Ordering::Acquire) && buf.filled()[start..].starts_with(b"\r") {
            self.drain.cancel();
        }
        if buf.filled()[start..].starts_with(b"y") {
            self.marked.notify_one();
        }
        if ended && self.unclean_end.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
        }
        result
    }
}

// The server's write half. While paused, what it wrote is not yet flushed.
pub(super) struct Outgoing {
    write: WriteHalf<DuplexStream>,
    pub(super) flushes: Flushes,
}

#[derive(Clone, Default)]
pub(super) struct Flushes(Arc<Flushing>);

#[derive(Default)]
struct Flushing {
    paused: AtomicBool,
    // Written since the last flush that succeeded, and whether a shutdown found
    // it so.
    unflushed: AtomicBool,
    shut_unflushed: AtomicBool,
    waker: AtomicWaker,
    slow_close: AtomicBool,
    shut: AtomicBool,
    plain: AtomicBool,
    notice_at_flush: OnceLock<HttpClosing>,
}

impl Flushes {
    pub(super) fn hold(&self) {
        self.0.paused.store(true, Ordering::Release);
    }

    pub(super) fn release(&self) {
        self.0.paused.store(false, Ordering::Release);
        self.0.waker.wake();
    }

    pub(super) fn shut_down(&self) -> bool {
        self.0.shut.load(Ordering::Acquire)
    }

    pub(super) fn shut_down_flushed(&self) -> bool {
        self.shut_down() && !self.0.shut_unflushed.load(Ordering::Acquire)
    }

    fn wrote(&self, written: &Poll<io::Result<usize>>) {
        if matches!(written, Poll::Ready(Ok(1..))) {
            self.0.unflushed.store(true, Ordering::Release);
        }
    }

    // Takes no vectored writes. Set before the server's first turn, which is
    // when Hyper asks.
    pub(super) fn write_plainly(&self) {
        self.0.plain.store(true, Ordering::Release);
    }

    // Notice begins inside the next flush, so after the server's last write and
    // before what Hyper does next.
    pub(super) fn notice_at_flush(&self, closing: &HttpClosing) {
        let _ = self.0.notice_at_flush.set(closing.clone());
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
        let written = Pin::new(&mut self.write).poll_write(cx, buf);
        self.flushes.wrote(&written);
        written
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.write).poll_write_vectored(cx, bufs);
        self.flushes.wrote(&written);
        written
    }

    fn is_write_vectored(&self) -> bool {
        !self.flushes.0.plain.load(Ordering::Acquire) && self.write.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.flushes.0.waker.register(cx.waker());
        if self.flushes.0.paused.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        if let Some(closing) = self.flushes.0.notice_at_flush.get() {
            closing.begin();
        }
        let flushed = Pin::new(&mut self.write).poll_flush(cx);
        if matches!(flushed, Poll::Ready(Ok(()))) {
            self.flushes.0.unflushed.store(false, Ordering::Release);
        }
        flushed
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.flushes.0.slow_close.swap(false, Ordering::AcqRel) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if self.flushes.0.unflushed.load(Ordering::Acquire) {
            self.flushes.0.shut_unflushed.store(true, Ordering::Release);
        }
        self.flushes.0.shut.store(true, Ordering::Release);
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
    pub(super) flushes: Flushes,
    // How many bytes the server has read.
    pub(super) taken: Arc<AtomicUsize>,
    pub(super) ended: Arc<AtomicBool>,
    pub(super) notice_at_end: Arc<AtomicBool>,
    pub(super) unclean_end: Arc<AtomicBool>,
    pub(super) drain_at_break: Arc<AtomicBool>,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl Served {
    // `window` is how many bytes the transport takes before its reader must read.
    pub(super) fn new(app: Router, window: usize) -> Self {
        let (lifecycle, _approval) = ShutdownHandle::new_with_readiness_approval();
        Self::under(&lifecycle, app, window)
    }

    pub(super) fn under(lifecycle: &ShutdownHandle, app: Router, window: usize) -> Self {
        let (client, server) = duplex(window);
        let (read, write) = split(server);
        let closing = HttpClosing::default();
        let drain = CancellationToken::new();
        let marked = Arc::new(Notify::new());
        let notice_at_end = Arc::new(AtomicBool::new(false));
        let unclean_end = Arc::new(AtomicBool::new(false));
        let drain_at_break = Arc::new(AtomicBool::new(false));
        let taken = Arc::new(AtomicUsize::new(0));
        let ended = Arc::new(AtomicBool::new(false));
        let peer = Peer {
            read,
            closing: closing.clone(),
            marked: marked.clone(),
            notice_at_end: notice_at_end.clone(),
            unclean_end: unclean_end.clone(),
            drain: drain.clone(),
            drain_at_break: drain_at_break.clone(),
            taken: taken.clone(),
            ended: ended.clone(),
        };
        let flushes = Flushes::default();
        let outgoing = Outgoing {
            write,
            flushes: flushes.clone(),
        };
        let io = ForcedCloseIo::new(join(peer, outgoing), Gate::new(), Default::default());
        let app = app.layer(middleware::from_fn(crate::low_level::operational_http));
        let exchange = Exchange::new(closing.clone(), drain.clone(), lifecycle.signal());
        let task = tokio::spawn(answer(io, (), app, exchange));
        Self {
            client,
            closing,
            drain,
            marked,
            flushes,
            taken,
            ended,
            notice_at_end,
            unclean_end,
            drain_at_break,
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

// Gives what `build` makes while a task takes the upload to its end.
pub(super) fn reading_behind(
    build: impl Fn() -> Response + Clone + Send + Sync + 'static,
) -> Router {
    let route = move |body: Body| {
        let build = build.clone();
        async move {
            tokio::spawn(async move {
                let mut parts = body.into_data_stream();
                while parts.next().await.is_some() {}
            });
            build()
        }
    };
    Router::new().route("/", post(route))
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
