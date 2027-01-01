use super::{
    Draining, ForcedCloseIo,
    completion::{Connections, may_hand_off_http1_transport},
    register_gated,
};
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderValue, Method, Request, StatusCode, Version, header::CONNECTION},
    response::{IntoResponse, Response},
    serve::Listener,
};
use batter_core::{RegistrationError, lifecycle::ShutdownSignal, registration::Registration};
use http_body::Body as _;
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    future::{Future, poll_fn},
    io::{self, IoSlice},
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

#[path = "closing_body.rs"]
mod body;
#[path = "closing_state.rs"]
mod state;
use body::{Answer, Upload};
use state::{Asked, Exchanges, KeepAlive, Received};

// What a closed connection still reads, so that closing it cannot reset it: for
// at most this long and this much.
const DISCARD_TIME: Duration = Duration::from_secs(5);
const DISCARD_BYTES: u64 = 16 * 1024 * 1024;

/// One-way HTTP/1 connection retirement notice, independent of lifecycle drain.
#[derive(Clone, Debug, Default)]
pub struct HttpClosing(CancellationToken);

impl HttpClosing {
    /// Let each connection give one more answer, the one under way or else its next, and close.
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

struct Transport<I> {
    io: ForcedCloseIo<I>,
    exchanges: Exchanges,
    // A byte that is not for Hyper has been taken off the socket.
    strayed: bool,
}

impl<I: AsyncRead + Unpin> AsyncRead for Transport<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.exchanges.holds_reads() {
            let filled = buf.filled().len();
            let read = Pin::new(&mut self.io).poll_read(cx, buf);
            // A notice can begin while this read is under way, and an end of
            // stream it found is then one to keep back.
            let added = buf.filled().len() - filled;
            let ended = matches!(&read, Poll::Ready(read) if is_end(read, added));
            if ended && self.exchanges.holds_reads() {
                return Poll::Pending;
            }
            return read;
        }
        // The socket is read up to its first byte all the same, so that a reset
        // is noticed. The end of the stream is not passed on.
        if !self.strayed {
            let mut first = [0];
            let mut stray = ReadBuf::new(&mut first);
            let read = ready!(Pin::new(&mut self.io).poll_read(cx, &mut stray));
            if !is_end(&read, stray.filled().len()) {
                read?;
                self.strayed = true;
                self.exchanges.unrouted();
            }
        }
        Poll::Pending
    }
}

// Whether a read found the end of the peer's stream. TLS reports one that came
// without `close_notify` as an error.
fn is_end(read: &io::Result<()>, added: usize) -> bool {
    match read {
        Ok(()) => added == 0,
        Err(error) => error.kind() == io::ErrorKind::UnexpectedEof,
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for Transport<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        // No waker is needed: the connection closes on this poll of Hyper.
        if self.exchanges.holds_writes() {
            return Poll::Pending;
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.exchanges.holds_writes() {
            return Poll::Pending;
        }
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.io).poll_flush(cx);
        if matches!(flushed, Poll::Ready(Ok(()))) {
            self.exchanges.flushed();
        }
        flushed
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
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
        strayed: false,
    };
    // The body of a refused offer stays here, unread: dropping it would close
    // Hyper's read side while the refusal may still be unflushed.
    let held = OnceLock::new();
    let service = service_fn(|request: Request<Incoming>| {
        exchanges.unrouted();
        let (app, peer, exchanges, held) = (app.clone(), peer.clone(), exchanges.clone(), &held);
        async move {
            let policy = NoUpgrade {
                offered: request.method() == Method::CONNECT
                    || may_hand_off_http1_transport(&request),
            };
            let asked = if policy.offered {
                Asked::Switch
            } else {
                Asked::Serve
            };
            let expected = if request.body().is_end_stream() {
                Received::Whole
            } else if policy.offered {
                // A refused switch leaves its body where it is.
                Received::Abandoned
            } else {
                Received::Arriving
            };
            let Some(id) = exchanges.admit(asked, expected) else {
                let _unread = request;
                return std::future::pending().await;
            };
            let version = request.version();
            let keep_alive = KeepAlive::asked(version, request.headers());
            let (parts, body) = request.into_parts();
            let body = if policy.offered {
                let _ = held.set(body);
                Body::empty()
            } else {
                Body::new(Upload::new(body, id, exchanges.clone()))
            };
            let mut request = Request::from_parts(parts, body);
            request.extensions_mut().insert(ConnectInfo(peer));
            request.extensions_mut().insert(policy);
            // Never hand Hyper a switch, even for a response produced
            // outside the operational middleware by the router itself.
            let mut answer = policy.enforce(app.oneshot(request).await?);
            if exchanges.answered(&answer, keep_alive.after(&answer)) {
                // Hyper otherwise rewrites close to keep-alive when it
                // downgrades a response for an HTTP/1.0 keep-alive peer.
                if version == Version::HTTP_10 {
                    *answer.version_mut() = version;
                }
                answer
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
            }
            Ok::<_, Infallible>(answer.map(|inner| Body::new(Answer::new(inner, exchanges))))
        }
    });
    let mut connection = http1::Builder::new().serve_connection(TokioIo::new(&mut io), service);
    let (mut noticed, mut stopped) = (false, false);
    // Some for a connection to close in order, saying whether the peer may still
    // be sending. Decided before Hyper is dropped, which ends an open upload.
    let ended = loop {
        tokio::select! {
            biased;
            // Both only wake the check below.
            () = exchanges.stopped(), if !stopped => stopped = true,
            () = exchanges.noticed(), if !noticed => noticed = true,
            ended = poll_fn(|cx| {
                // Asked before Hyper is polled again, so that a connection already
                // over takes nothing more and answers nothing more.
                if let Some(peer_may_send) = exchanges.over() {
                    return Poll::Ready(Some(peer_may_send));
                }
                // Hyper then closes after this exchange. Left on, it can be idle
                // with the answer still queued, and puts a 400 for what follows
                // into or behind it, or fails with it half sent. Asked on every
                // poll: drain can show before anything wakes the connection for it.
                if exchanges.hyper_would_read_on() {
                    Pin::new(&mut connection).graceful_shutdown();
                }
                match Pin::new(&mut connection).poll(cx) {
                    Poll::Ready(Ok(())) => Poll::Ready(Some(exchanges.peer_may_send())),
                    // An error met with the closing answer already away leaves
                    // that answer to be protected like any other.
                    Poll::Ready(Err(_)) => Poll::Ready(exchanges.over()),
                    Poll::Pending => exchanges
                        .over()
                        .map_or(Poll::Pending, |peer_may_send| Poll::Ready(Some(peer_may_send))),
                }
            }) => break ended,
        }
    };
    // What Hyper read past the last request it took.
    let buffered = !connection.into_parts().read_buf.is_empty();
    let Some(peer_may_send) = ended else {
        return;
    };
    // Hyper has not shut the transport down where this loop ended the
    // connection, or after an upgrade offer. TLS needs it to say that the answer
    // ended here.
    let _ = io.shutdown().await;
    if !exchanges.discards() {
        return;
    }
    // A finished download with nothing waiting is let go without a wait.
    let bytes = if peer_may_send || buffered {
        DISCARD_BYTES
    } else if has_arrived(&mut io.io).await {
        DISCARD_BYTES - 1
    } else {
        return;
    };
    discard(&mut io.io, bytes).await;
}

// Whether a byte already waits on the transport, which this takes. One turn lets
// the runtime see it; nothing further is waited for.
async fn has_arrived(io: &mut (impl AsyncRead + Unpin)) -> bool {
    tokio::task::yield_now().await;
    let mut first = [0];
    poll_fn(|cx| {
        let mut buf = ReadBuf::new(&mut first);
        let read = Pin::new(&mut *io).poll_read(cx, &mut buf);
        Poll::Ready(matches!(read, Poll::Ready(Ok(()))) && !buf.filled().is_empty())
    })
    .await
}

// Closing a socket with bytes still to receive resets it, which can cut an
// answer still on its way.
async fn discard(io: &mut (impl AsyncRead + Unpin), bytes: u64) {
    let mut arriving = io.take(bytes);
    let mut discarded = tokio::io::sink();
    let copy = tokio::io::copy(&mut arriving, &mut discarded);
    let _ = tokio::time::timeout(DISCARD_TIME, copy).await;
}

#[cfg(test)]
#[path = "closing_tests.rs"]
mod tests;
