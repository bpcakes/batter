use super::completion::{Connections as TrackedConnections, TransportCompletion};
use crate::lock;
use atomic_waker::AtomicWaker;
use axum::serve::Listener;
use batter_core::lifecycle::ShutdownSignal;
use std::{
    collections::HashMap,
    fmt,
    future::Future,
    io::{self, IoSlice},
    pin::{Pin, pin},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::Instant,
};

#[derive(Default)]
pub(super) struct Gate {
    closed: AtomicBool,
    connections: Mutex<Connections>,
}

#[derive(Default)]
struct Connections {
    next: u64,
    pollers: HashMap<u64, Arc<Pollers>>,
}

#[derive(Default)]
struct Pollers {
    read: AtomicWaker,
    write: AtomicWaker,
}

impl Gate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(super) fn listener<L: Listener>(
        self: &Arc<Self>,
        inner: L,
        connections: TrackedConnections,
    ) -> ForcedCloseListener<L> {
        ForcedCloseListener {
            inner,
            gate: self.clone(),
            connections,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    // Publish closed before taking wakers; every poll rereads after storing its
    // waker so no poll can miss a close.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let pollers: Vec<_> = lock(&self.connections).pollers.values().cloned().collect();
        // Waking application tasks happens outside the registry lock.
        for connection in pollers {
            connection.read.wake();
            connection.write.wake();
        }
    }

    // Record the waker on every poll, even ready ones: Hyper may later block on
    // a response body without re-polling I/O, and forced close must still wake it.
    fn enter(&self, slot: &AtomicWaker, cx: &Context<'_>) -> bool {
        if self.is_closed() {
            drop(slot.take());
            return true;
        }
        slot.register(cx.waker());
        if self.is_closed() {
            drop(slot.take());
            return true;
        }
        false
    }
}

fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "connection closed at forced shutdown",
    )
}

pub(super) trait StopClock {
    fn cancelled(&self) -> impl Future<Output = ()> + Send;
    fn abort_deadline(&self) -> Option<Instant>;
    fn abort_deadline_before(&self, known: Instant) -> impl Future<Output = Instant> + Send;
    fn cancelled_at(&self) -> Option<Instant>;
}

impl StopClock for ShutdownSignal {
    fn cancelled(&self) -> impl Future<Output = ()> + Send {
        ShutdownSignal::cancelled(self)
    }

    fn cancelled_at(&self) -> Option<Instant> {
        ShutdownSignal::forced_cancellation_at(self)
    }

    fn abort_deadline(&self) -> Option<Instant> {
        ShutdownSignal::abort_deadline(self)
    }

    fn abort_deadline_before(&self, known: Instant) -> impl Future<Output = Instant> + Send {
        ShutdownSignal::abort_deadline_before(self, known)
    }
}

pub(super) async fn serve<F, C>(serving: F, signal: C, gate: Arc<Gate>) -> io::Result<()>
where
    F: Future<Output = io::Result<()>>,
    C: StopClock,
{
    let mut serving = pin!(serving);
    let closing = async {
        signal.cancelled().await;
        let cancelled = signal.cancelled_at().unwrap_or_else(Instant::now);
        while let Some(abort) = signal.abort_deadline() {
            let close = cancelled + abort.saturating_duration_since(cancelled) / 2;
            if close <= Instant::now() {
                break;
            }
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(close) => break,
                _ = signal.abort_deadline_before(abort) => {}
            }
        }
        // No interval left, at cancellation or because the deadline moved into
        // the past, even while a stale midpoint won the race above: the wrapper
        // abort decides, and closing would only race it. Nor is there a known
        // interval without a deadline, so cancelled handlers keep their share.
        if signal
            .abort_deadline()
            .is_none_or(|abort| abort <= Instant::now())
        {
            std::future::pending::<()>().await;
        }
        gate.close();
    };
    tokio::select! {
        biased;
        result = &mut serving => return result,
        () = closing => {}
    }
    serving.await
}

pub(super) struct ForcedCloseListener<L> {
    inner: L,
    gate: Arc<Gate>,
    connections: TrackedConnections,
}

impl<L: Listener> Listener for ForcedCloseListener<L> {
    type Io = ForcedCloseIo<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, address) = self.inner.accept().await;
        (
            ForcedCloseIo::new(io, self.gate.clone(), self.connections.transport()),
            address,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// Connection I/O wrapper installed by registered servers to fail reads and writes on forced
/// shutdown. Downcast HTTP/1 upgrades as `TokioIo<ForcedCloseIo<I>>` (preserving any
/// returned prefix bytes); upgraded connections and inner I/O bypass server tracking and
/// must observe application shutdown directly.
///
/// ```
/// use axum::body::Bytes;
/// use batter_axum::low_level::ForcedCloseIo;
/// use hyper_util::{rt::TokioIo, server::conn::auto::upgrade::downcast};
/// use tokio::{io::AsyncReadExt, net::TcpStream};
///
/// // `upgraded` is what `hyper::upgrade::on` resolved to for a request served
/// // over a `TcpListener`. The socket comes back with the bytes Hyper
/// // already took from it.
/// fn recover(upgraded: hyper::upgrade::Upgraded) -> Option<(TcpStream, Bytes)> {
///     let parts = downcast::<TokioIo<ForcedCloseIo<TcpStream>>>(upgraded).ok()?;
///     Some((parts.io.into_inner().into_inner(), parts.read_buf))
/// }
///
/// // The upgraded protocol's opening bytes, at least `wanted` of them unless
/// // the peer closes first: the buffered ones, then what the socket yields.
/// async fn opening(
///     upgraded: hyper::upgrade::Upgraded,
///     wanted: usize,
/// ) -> std::io::Result<(TcpStream, Vec<u8>)> {
///     let (mut socket, buffered) =
///         recover(upgraded).ok_or(std::io::ErrorKind::Unsupported)?;
///     let mut protocol = buffered.to_vec();
///     while protocol.len() < wanted && socket.read_buf(&mut protocol).await? != 0 {}
///     Ok((socket, protocol))
/// }
/// # let _ = opening;
/// ```
pub struct ForcedCloseIo<I> {
    // Declared before `entry` so the inner transport destructor completes
    // before `Entry::drop` releases its completion token.
    inner: I,
    entry: Entry,
}

struct Entry {
    gate: Arc<Gate>,
    id: u64,
    pollers: Arc<Pollers>,
    completion: TransportCompletion,
    response: Option<super::closing::ResponseProgress>,
}

impl Entry {
    fn reading(&self, cx: &Context<'_>) -> bool {
        self.gate.enter(&self.pollers.read, cx)
    }

    fn writing(&self, cx: &Context<'_>) -> bool {
        self.gate.enter(&self.pollers.write, cx)
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        lock(&self.gate.connections).pollers.remove(&self.id);
        self.completion.release();
    }
}

impl<I> ForcedCloseIo<I> {
    fn new(inner: I, gate: Arc<Gate>, completion: TransportCompletion) -> Self {
        let pollers = Arc::new(Pollers::default());
        let id = {
            let mut connections = lock(&gate.connections);
            let id = connections.next;
            connections.next += 1;
            connections.pollers.insert(id, pollers.clone());
            id
        };
        Self {
            inner,
            entry: Entry {
                gate,
                id,
                pollers,
                completion,
                response: None,
            },
        }
    }

    pub(super) fn watch_response(&mut self, response: super::closing::ResponseProgress) {
        self.entry.response = Some(response);
    }

    pub(super) fn completion(&self) -> TransportCompletion {
        self.entry.completion.clone()
    }

    /// Borrow the inner listener I/O, such as for inspecting socket addresses or TLS state.
    /// I/O performed directly on `&I` bypasses forced-shutdown failure and waker cancellation.
    pub fn get_ref(&self) -> &I {
        &self.inner
    }

    /// Unwrap the inner listener I/O and unregister this connection from forced shutdown.
    /// Use only for post-upgrade connections managed by application shutdown observation.
    pub fn into_inner(self) -> I {
        // The registration goes first, while the I/O is still an owned
        // local, so nothing runs after it is on its way out.
        let Self { inner, entry } = self;
        drop(entry);
        inner
    }
}

impl<I> fmt::Debug for ForcedCloseIo<I> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ForcedCloseIo")
            .finish_non_exhaustive()
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for ForcedCloseIo<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.entry.reading(cx) {
            return Poll::Ready(Err(closed()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for ForcedCloseIo<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.entry.writing(cx) {
            return Poll::Ready(Err(closed()));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.entry.writing(cx) {
            return Poll::Ready(Err(closed()));
        }
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.entry.writing(cx) {
            return Poll::Ready(Err(closed()));
        }
        let flushed = Pin::new(&mut self.inner).poll_flush(cx);
        if let Poll::Ready(Ok(())) = flushed
            && self
                .entry
                .response
                .as_ref()
                .is_some_and(super::closing::ResponseProgress::pause_flush)
        {
            // Yield once before Hyper can dispatch a pipelined request in
            // this same poll. The driver disables keep-alive on its next poll.
            self.entry.response = None;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        flushed
    }

    // A closed gate also fails shutdown: a transport that must write to finish
    // closing would otherwise wait on the same stalled peer.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.entry.writing(cx) {
            return Poll::Ready(Err(closed()));
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[path = "forced_close_tests.rs"]
mod tests;
