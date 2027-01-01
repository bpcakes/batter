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
use batter_core::{RegistrationError, registration::Registration};
use http_body::{Body as _, Frame, SizeHint};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    future::poll_fn,
    io::{self, IoSlice},
    pin::{Pin, pin},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::{sync::CancellationToken, task::task_tracker::TaskTrackerToken};
use tower::ServiceExt;

// Long enough for a peer to read the close and stop sending.
const LINGER: Duration = Duration::from_secs(5);

/// One-way HTTP/1 connection retirement notice, independent of lifecycle drain.
#[derive(Clone, Debug, Default)]
pub struct HttpClosing(CancellationToken);

impl HttpClosing {
    /// Retire connections after their current answer, leaving the listener running.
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
    register_gated(registration, name, move |gate, connections, draining| {
        serve(
            gate.listener(listener, connections.clone()),
            router.with_state(()),
            connections.clone(),
            draining,
            closing,
        )
    })
}

async fn serve<
    I: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    L: Listener<Io = ForcedCloseIo<I>, Addr: Clone + Sync + 'static>,
>(
    mut listener: L,
    router: Router,
    connections: Connections,
    mut draining: Draining,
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
        let stopping = stop.clone();
        let notice = closing.clone();
        let app = router.clone();
        tokio::spawn(async move {
            // Keep the task tracked until both the service and transport are gone.
            let _completion = token;
            answer(io, peer, app, notice, stopping).await;
        });
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NoUpgrade {
    connect: bool,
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
        let switches = self.offered
            || response.status() == StatusCode::SWITCHING_PROTOCOLS
            || (self.connect && response.status().is_success());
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
    drain: CancellationToken,
    refused: Arc<AtomicBool>,
    // From the moment an answer exists until all of it is on the transport.
    unsent: Arc<AtomicBool>,
    // The transport did not take everything Hyper last offered it.
    blocked: Arc<AtomicBool>,
    answers: Connections,
    uploads: Connections,
}

impl Exchanges {
    fn new(notice: HttpClosing, drain: CancellationToken) -> Self {
        Self {
            notice,
            drain,
            refused: Arc::default(),
            unsent: Arc::default(),
            blocked: Arc::default(),
            answers: Connections::new(),
            uploads: Connections::new(),
        }
    }

    fn retiring(&self) -> bool {
        self.notice.is_closing()
            || self.drain.is_cancelled()
            || self.refused.load(Ordering::Acquire)
    }

    fn owes_last_answer(&self) -> bool {
        self.retiring() && self.unsent.load(Ordering::Acquire)
    }

    fn is_idle(&self) -> bool {
        !self.unsent.load(Ordering::Acquire) && self.answers.is_empty() && self.uploads.is_empty()
    }

    // Ask only between polls of Hyper: it offers everything it has encoded to
    // the transport before it yields. A retiring connection is finished once
    // its answers are out, even while an upload is still open.
    fn is_finished(&self) -> bool {
        if self.blocked.load(Ordering::Acquire) || !self.answers.is_empty() {
            return false;
        }
        if self.retiring() && (self.unsent.load(Ordering::Acquire) || !self.uploads.is_empty()) {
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

// A request body counts as open until it has been read to its end or dropped.
struct Upload {
    inner: Incoming,
    open: Option<TaskTrackerToken>,
}

impl Upload {
    fn new(inner: Incoming, uploads: &Connections) -> Self {
        let open = (!inner.is_end_stream()).then(|| uploads.token());
        Self { inner, open }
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
        if frame.is_none() || self.inner.is_end_stream() {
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

async fn answer<I, A>(
    io: ForcedCloseIo<I>,
    peer: A,
    app: Router,
    notice: HttpClosing,
    stopping: CancellationToken,
) where
    I: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    A: Clone + Send + Sync + 'static,
{
    let exchanges = Exchanges::new(notice, stopping);
    let mut io = Transport {
        io,
        exchanges: exchanges.clone(),
    };
    // The body of a refused switch stays here, unread: dropping it would let
    // Hyper finish while the refusal is still unflushed, and lose it.
    let held = OnceLock::new();
    let service = service_fn(|request: Request<Incoming>| {
        // Hyper can offer a pipelined request before the last answer has left.
        // A retiring connection never takes it.
        let answering = (!exchanges.owes_last_answer()).then(|| exchanges.answers.token());
        let (app, peer, exchanges, held) = (app.clone(), peer.clone(), exchanges.clone(), &held);
        async move {
            let Some(answering) = answering else {
                let _unread = request;
                return std::future::pending().await;
            };
            let version = request.version();
            let policy = NoUpgrade {
                connect: request.method() == Method::CONNECT,
                offered: may_hand_off_http1_transport(&request),
            };
            let (parts, body) = request.into_parts();
            let body = if policy.offered {
                let _ = held.set(body);
                Body::empty()
            } else {
                Body::new(Upload::new(body, &exchanges.uploads))
            };
            let mut request = Request::from_parts(parts, body);
            request.extensions_mut().insert(ConnectInfo(peer));
            request.extensions_mut().insert(policy);
            // Never hand Hyper a switch, even for a response produced
            // outside the operational middleware by the router itself.
            let mut answer = policy.enforce(app.oneshot(request).await?);
            if answer.extensions().get::<Refused>().is_some() {
                exchanges.refused.store(true, Ordering::Release);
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
            Ok::<_, Infallible>(answer.map(|body| Connections::holding(answering, body)))
        }
    });
    let retired = {
        let mut connection =
            pin!(http1::Builder::new().serve_connection(TokioIo::new(&mut io), service));
        let (mut noticed, mut drained) = (false, false);
        loop {
            tokio::select! {
                biased;
                () = exchanges.drain.cancelled(), if !drained => {
                    drained = true;
                    // Hyper's own shutdown can discard unflushed bytes, so it
                    // is only asked to stop while nothing is owed.
                    if exchanges.is_idle() {
                        connection.as_mut().graceful_shutdown();
                    }
                }
                // Only wakes the poll below, which then weighs the notice.
                () = exchanges.notice.0.cancelled(), if !noticed => noticed = true,
                retired = poll_fn(|cx| match connection.as_mut().poll(cx) {
                    Poll::Ready(_) => Poll::Ready(false),
                    Poll::Pending if exchanges.is_finished() => Poll::Ready(true),
                    Poll::Pending => Poll::Pending,
                }) => break retired,
            }
        }
    };
    // Hyper has let go of the transport, so closing it falls to us. Dropping a
    // socket the peer still writes to resets it and can discard the end of an
    // answer, so what arrives after the close is read and thrown away.
    if retired && io.shutdown().await.is_ok() {
        let mut arriving = tokio::io::sink();
        let _ = tokio::time::timeout(LINGER, tokio::io::copy(&mut io.io, &mut arriving)).await;
    }
}

#[cfg(test)]
#[path = "closing_tests.rs"]
mod tests;
