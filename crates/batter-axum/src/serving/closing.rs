use super::{
    Draining, ForcedCloseIo,
    completion::{Connections, may_hand_off_http1_transport},
    register_gated,
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::ConnectInfo,
    http::{HeaderValue, Method, Request, StatusCode, Version, header::CONNECTION},
    response::{IntoResponse, Response},
    serve::Listener,
};
use batter_core::{RegistrationError, lifecycle::ShutdownSignal, registration::Registration};
use http_body::{Body as _, Frame, SizeHint};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    future::poll_fn,
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::{sync::CancellationToken, task::task_tracker::TaskTrackerToken};
use tower::ServiceExt;

// Long enough for a peer to read the close and stop sending.
const LINGER: Duration = Duration::from_secs(5);
// Long enough for the runtime to see what has already reached the socket.
const ARRIVED: Duration = Duration::from_millis(1);

/// One-way HTTP/1 connection retirement notice, independent of lifecycle drain.
#[derive(Clone, Debug, Default)]
pub struct HttpClosing(CancellationToken);

impl HttpClosing {
    /// Retire each connection after its current answer (an idle one after its next); keep listening.
    pub fn begin(&self) {
        self.0.cancel();
    }

    /// Whether early connection retirement has begun.
    pub fn is_closing(&self) -> bool {
        self.0.is_cancelled()
    }
}

pub(crate) fn register<L: Listener<Addr: Clone + Sync + 'static>>(
    registration: Registration<'_>,
    name: &'static str,
    listener: L,
    router: Router,
    closing: HttpClosing,
) -> Result<(), RegistrationError> {
    register_gated(
        registration,
        name,
        move |gate, connections, draining, shutdown| {
            serve(
                gate.listener(listener, connections.clone()),
                router.with_state(()),
                connections.clone(),
                draining,
                shutdown,
                closing,
            )
        },
    )
}

async fn serve<
    I: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    L: Listener<Io = ForcedCloseIo<I>, Addr: Clone + Sync + 'static>,
>(
    mut listener: L,
    router: Router,
    connections: Connections,
    mut draining: Draining,
    shutdown: ShutdownSignal,
    closing: HttpClosing,
) -> std::io::Result<()> {
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    loop {
        let (io, peer) = tokio::select! {
            biased;
            () = &mut draining => return Ok(()),
            accepted = listener.accept() => accepted,
        };
        let token = connections.token();
        let exchanges = Exchanges::new(closing.clone(), stop.clone(), shutdown.clone());
        let app = router.clone();
        tokio::spawn(async move {
            // Keep the task tracked until both the service and transport are gone.
            let _completion = token;
            answer(io, peer, app, exchanges).await;
        });
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NoUpgrade {
    offered: bool,
}

#[derive(Clone, Copy)]
struct Refused;

impl NoUpgrade {
    // The request asks to leave HTTP, so its route must not run.
    pub(crate) fn offered(self) -> bool {
        self.offered
    }

    pub(crate) fn enforce(self, response: Response) -> Response {
        // A refusal made inside the operational middleware already carries its headers.
        let refused = response.extensions().get::<Refused>().is_some();
        let switches = self.offered || response.status() == StatusCode::SWITCHING_PROTOCOLS;
        if switches && !refused {
            Self::refusal()
        } else {
            response
        }
    }

    // A refusal must remain private even for a group that forbids referrers.
    pub(crate) fn refusal() -> Response {
        let mut answer = StatusCode::NOT_IMPLEMENTED.into_response();
        crate::browser::PrivateResponsePolicy::NoReferrer.apply(answer.headers_mut());
        answer.extensions_mut().insert(Refused);
        answer
    }
}

// What one connection still owes its peer.
#[derive(Clone)]
struct Exchanges {
    notice: HttpClosing,
    // Wakes the connection once the accept loop stops; `shutdown` shows drain
    // before that.
    drain: CancellationToken,
    shutdown: ShutdownSignal,
    // A switch was refused or a request turned away: Hyper gets no more bytes,
    // and the connection closes once nothing is running.
    must_close: Arc<AtomicBool>,
    // Set when an answer exists, cleared once a poll of Hyper has left it all
    // on the transport.
    unsent: Arc<AtomicBool>,
    // The last write or flush offered to the transport is pending.
    blocked: Arc<AtomicBool>,
    // The peer may still be sending a request that nothing here will read.
    unheard: Arc<AtomicBool>,
    // Requests whose answer does not exist yet.
    handling: Connections,
    // Answer bodies Hyper has not let go of.
    answers: Connections,
    uploads: Connections,
}

impl Exchanges {
    fn new(notice: HttpClosing, drain: CancellationToken, shutdown: ShutdownSignal) -> Self {
        Self {
            notice,
            drain,
            shutdown,
            must_close: Arc::default(),
            unsent: Arc::default(),
            blocked: Arc::default(),
            unheard: Arc::default(),
            handling: Connections::new(),
            answers: Connections::new(),
            uploads: Connections::new(),
        }
    }

    fn draining(&self) -> bool {
        self.shutdown.is_draining() || self.drain.is_cancelled()
    }

    fn retiring(&self) -> bool {
        self.notice.is_closing() || self.draining() || self.must_close.load(Ordering::Acquire)
    }

    fn close_once_done(&self) {
        self.must_close.store(true, Ordering::Release);
    }

    fn owes_last_answer(&self) -> bool {
        self.retiring() && self.unsent.load(Ordering::Acquire)
    }

    fn is_idle(&self) -> bool {
        !self.unsent.load(Ordering::Acquire)
            && self.handling.is_empty()
            && self.answers.is_empty()
            && self.uploads.is_empty()
    }

    // The count is read first: `Upload::drop` marks before it gives its count up,
    // so one of the two is seen from another thread.
    fn expects_more(&self) -> bool {
        !self.uploads.is_empty() || self.unheard.load(Ordering::Acquire)
    }

    // Ask only between polls of Hyper: it offers everything it has encoded to
    // the transport before it yields. With nothing running, drain closes at once;
    // a notice waits for one more request unless an exchange is still open.
    fn is_finished(&self) -> bool {
        if self.blocked.load(Ordering::Acquire) || !self.answers.is_empty() {
            return false;
        }
        if !self.handling.is_empty() {
            // Every answer produced before the one being handled has left.
            self.unsent.store(false, Ordering::Release);
            return false;
        }
        let open = self.unsent.load(Ordering::Acquire) || !self.uploads.is_empty();
        if self.draining()
            || self.must_close.load(Ordering::Acquire)
            || (self.notice.is_closing() && open)
        {
            return true;
        }
        self.unsent.store(false, Ordering::Release);
        false
    }
}

struct Transport<I> {
    io: ForcedCloseIo<I>,
    exchanges: Exchanges,
}

impl<I> Transport<I> {
    fn note<T>(&self, poll: Poll<T>) -> Poll<T> {
        self.exchanges
            .blocked
            .store(poll.is_pending(), Ordering::Release);
        poll
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for Transport<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Given the rest of a refused request's body, Hyper would finish and
        // discard a refusal it has not flushed.
        if self.exchanges.must_close.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        let (filled, room) = (buf.filled().len(), buf.remaining());
        let read = Pin::new(&mut self.io).poll_read(cx, buf);
        // Hyper drops the rest of an answer when it sees the peer's write half
        // close, so a retiring connection keeps that end of file from it. With
        // an upload still open, it means the upload was cut short.
        if room > 0
            && matches!(read, Poll::Ready(Ok(())))
            && buf.filled().len() == filled
            && self.exchanges.owes_last_answer()
            && self.exchanges.uploads.is_empty()
        {
            return Poll::Pending;
        }
        read
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for Transport<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.io).poll_write(cx, buf);
        self.note(written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.note(written)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.io).poll_flush(cx);
        self.note(flushed)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

// A request body counts as open until it is read to its end or dropped. Dropped
// before its end, the peer may still be sending it.
struct Upload {
    inner: Incoming,
    open: Option<TaskTrackerToken>,
    unheard: Arc<AtomicBool>,
}

impl Upload {
    fn new(inner: Incoming, exchanges: &Exchanges) -> Self {
        let open = (!inner.is_end_stream()).then(|| exchanges.uploads.token());
        let unheard = exchanges.unheard.clone();
        Self {
            inner,
            open,
            unheard,
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if self.open.is_some() {
            self.unheard.store(true, Ordering::Release);
        }
    }
}

impl http_body::Body for Upload {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        // Trailers end the message, though `Incoming` does not say so.
        let trailers = matches!(&frame, Some(Ok(part)) if part.is_trailers());
        if trailers || frame.is_none() || self.inner.is_end_stream() {
            self.open = None;
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

async fn answer<I, A>(io: ForcedCloseIo<I>, peer: A, app: Router, exchanges: Exchanges)
where
    I: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    A: Clone + Send + Sync + 'static,
{
    let mut io = Transport {
        io,
        exchanges: exchanges.clone(),
    };
    // The body of a refused offer stays here, unread: dropping it would close
    // Hyper's read side while the refusal may still be unflushed.
    let held = OnceLock::new();
    let service = service_fn(|request: Request<Incoming>| {
        // The peer pipelines, and may send more after what is read here.
        if !exchanges.is_idle() {
            exchanges.unheard.store(true, Ordering::Release);
        }
        let (app, peer, exchanges, held) = (app.clone(), peer.clone(), exchanges.clone(), &held);
        async move {
            // Hyper can call for a pipelined request long before it first polls
            // the answer, so this is weighed at that poll. A retiring
            // connection takes a request only while idle.
            if exchanges.retiring() && !exchanges.is_idle() {
                exchanges.close_once_done();
                let _unread = request;
                return std::future::pending().await;
            }
            exchanges.unheard.store(false, Ordering::Release);
            let handling = exchanges.handling.token();
            let version = request.version();
            let policy = NoUpgrade {
                offered: request.method() == Method::CONNECT
                    || may_hand_off_http1_transport(&request),
            };
            let (parts, body) = request.into_parts();
            let body = if policy.offered {
                let _ = held.set(body);
                exchanges.unheard.store(true, Ordering::Release);
                Body::empty()
            } else {
                Body::new(Upload::new(body, &exchanges))
            };
            let mut request = Request::from_parts(parts, body);
            request.extensions_mut().insert(ConnectInfo(peer));
            request.extensions_mut().insert(policy);
            // Never hand Hyper a switch, even for a response produced
            // outside the operational middleware by the router itself.
            let mut answer = policy.enforce(app.oneshot(request).await?);
            if answer.extensions().get::<Refused>().is_some() {
                exchanges.close_once_done();
            }
            exchanges.unsent.store(true, Ordering::Release);
            if exchanges.retiring() {
                // Hyper otherwise rewrites close to keep-alive when it
                // downgrades a response for an HTTP/1.0 keep-alive peer.
                if version == Version::HTTP_10 {
                    *answer.version_mut() = version;
                }
                answer
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
            }
            let answering = exchanges.answers.token();
            drop(handling);
            Ok::<_, Infallible>(answer.map(|body| Connections::holding(answering, body)))
        }
    });
    let mut connection = http1::Builder::new().serve_connection(TokioIo::new(&mut io), service);
    let (mut noticed, mut drained) = (false, false);
    let failed = loop {
        tokio::select! {
            biased;
            // Both only wake the poll below, which then weighs the change.
            () = exchanges.drain.cancelled(), if !drained => drained = true,
            () = exchanges.notice.0.cancelled(), if !noticed => noticed = true,
            failed = poll_fn(|cx| match Pin::new(&mut connection).poll(cx) {
                Poll::Ready(ended) => Poll::Ready(ended.is_err()),
                Poll::Pending if exchanges.is_finished() => Poll::Ready(false),
                Poll::Pending => Poll::Pending,
            }) => break failed,
        }
    };
    // Read before Hyper is dropped, which ends an open upload and wakes its reader.
    let expected = exchanges.expects_more();
    // What Hyper read past the last request it answered.
    let unread = !connection.into_parts().read_buf.is_empty();
    if failed {
        return;
    }
    // Hyper has not shut the transport down where `is_finished` ended the loop,
    // or after an upgrade offer. TLS needs it to say that the answer ended here.
    let _ = io.shutdown().await;
    // Dropping a socket the peer still writes to resets it and can discard the
    // end of an answer, so what arrives after the close is read and thrown away.
    // A peer with nothing on its way is not waited for: that would hold up drain.
    if exchanges.retiring() && (expected || unread || has_arrived(&mut io.io).await) {
        let mut arriving = tokio::io::sink();
        let _ = tokio::time::timeout(LINGER, tokio::io::copy(&mut io.io, &mut arriving)).await;
    }
}

// Bytes Hyper never read: it stops once a read has to wait, and a refusal or a
// turned-away request holds it off.
async fn has_arrived(io: &mut (impl AsyncRead + Unpin)) -> bool {
    let mut first = [0];
    matches!(
        tokio::time::timeout(ARRIVED, io.read(&mut first)).await,
        Ok(Ok(1..))
    )
}

#[cfg(test)]
#[path = "closing_tests.rs"]
mod tests;
