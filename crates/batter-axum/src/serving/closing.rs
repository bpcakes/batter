use super::{
    Draining, ForcedCloseIo,
    completion::{Connections, may_hand_off_http1_transport},
    register_gated,
};
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderValue, Method, Request, StatusCode, header::CONNECTION},
    response::{IntoResponse, Response},
    serve::Listener,
};
use batter_core::{RegistrationError, lifecycle::ShutdownSignal, registration::Registration};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    future::{Future, poll_fn},
    io::{self, IoSlice},
    pin::{Pin, pin},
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
use body::{Answer, Mark, Upload};
use state::{Exchange, Turn};

// What a closed connection still reads, so that closing it cannot reset it: for
// at most this long and this much.
const DISCARD_TIME: Duration = Duration::from_secs(5);
const DISCARD_BYTES: u64 = 16 * 1024 * 1024;

// What the peer may still be sending as its connection ends.
#[derive(Clone, Copy, PartialEq)]
enum Rest {
    // Nothing is known to be missing, so only what already waits is taken.
    Read,
    // Nobody here has read all of it, so it is waited for.
    Unread,
}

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
        let exchange = Exchange::new(closing.clone(), stop.clone(), shutdown.clone());
        let app = router.clone();
        tokio::spawn(async move {
            // Keep the task tracked until both the service and transport are gone.
            let _completion = token;
            answer(io, peer, app, exchange).await;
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
    exchange: Exchange,
    // What of the last answer the peer had not taken when Hyper let go of it.
    tail: Vec<u8>,
}

impl<I: AsyncRead + Unpin> AsyncRead for Transport<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let filled = buf.filled().len();
        let read = ready!(Pin::new(&mut self.io).poll_read(cx, buf));
        // Hyper gets nothing once the answer is to be taken from it, also by a
        // notice that began inside this read. No waker is needed: the connection
        // leaves Hyper on this turn.
        if self.exchange.hands_over() {
            self.exchange.unrouted();
            buf.set_filled(filled);
            return Poll::Pending;
        }
        if is_end(&read, buf.filled().len() - filled) && self.exchange.hides_end() {
            return Poll::Pending;
        }
        Poll::Ready(read)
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
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.tail.is_empty() {
            let wrote = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
            if wrote.is_ready() || !this.exchange.hands_over() {
                return wrote;
            }
        }
        for buf in bufs {
            this.tail.extend_from_slice(buf);
        }
        Poll::Ready(Ok(bufs.iter().map(|buf| buf.len()).sum()))
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.exchange.hands_over() {
            self.exchange.flushed();
            return Poll::Pending;
        }
        ready!(Pin::new(&mut self.io).poll_flush(cx))?;
        self.exchange.flushed();
        // A notice can begin while this flush is under way.
        if self.exchange.is_out() {
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

async fn answer<I, A>(io: ForcedCloseIo<I>, peer: A, app: Router, exchange: Exchange)
where
    I: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    A: Clone + Send + Sync + 'static,
{
    let mut io = Transport {
        io,
        exchange: exchange.clone(),
        tail: Vec::new(),
    };
    let service = service_fn(|request: Request<Incoming>| {
        exchange.unrouted();
        let (app, peer, exchange) = (app.clone(), peer.clone(), exchange.clone());
        async move {
            let policy = NoUpgrade {
                offered: request.method() == Method::CONNECT
                    || may_hand_off_http1_transport(&request),
            };
            let mark = Mark::of(request.body());
            if !exchange.admit(mark.clone()) {
                let _unread = request;
                return std::future::pending().await;
            }
            let mut request = request.map(|body| Body::new(Upload::new(body, mark)));
            request.extensions_mut().insert(ConnectInfo(peer));
            request.extensions_mut().insert(policy);
            // Never hand Hyper a switch, even for a response produced
            // outside the operational middleware by the router itself.
            let mut answer = policy.enforce(app.oneshot(request).await?);
            if exchange.retiring() || answer.extensions().get::<Refused>().is_some() {
                exchange.end_here();
            }
            exchange.answered();
            if exchange.is_last() {
                // Hyper is given the answer only once the connection has told
                // it, on a turn of its own: Hyper can poll this again before.
                poll_fn(|cx| {
                    if exchange.is_told() {
                        return Poll::Ready(());
                    }
                    cx.waker().wake_by_ref();
                    Poll::Pending
                })
                .await;
                answer
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
            }
            exchange.answering();
            Ok::<_, Infallible>(Answer::wrap(answer, exchange))
        }
    });
    let mut connection = http1::Builder::new().serve_connection(TokioIo::new(&mut io), service);
    let (mut noticed, mut stopped) = (false, false);
    let in_order = loop {
        tokio::select! {
            biased;
            // Both only wake the check below.
            () = exchange.stopped(), if !stopped => stopped = true,
            () = exchange.noticed(), if !noticed => noticed = true,
            in_order = poll_fn(|cx| {
                match exchange.turn() {
                    Turn::Over => return Poll::Ready(true),
                    // Hyper then takes up nothing behind this answer.
                    Turn::Tell => Pin::new(&mut connection).graceful_shutdown(),
                    Turn::Poll => {}
                }
                let polled = Pin::new(&mut connection).poll(cx);
                if exchange.is_out() {
                    return Poll::Ready(true);
                }
                // Hyper can drop the last answer's body and ask for no flush
                // behind it in the same turn.
                if exchange.hands_over() {
                    cx.waker().wake_by_ref();
                }
                polled.map(|ended| ended.is_ok())
            }) => break in_order,
        }
    };
    // What Hyper read past the last request it took. A peer may put a line break
    // behind a body, which starts nothing and is not waited behind.
    let read_past = connection.into_parts().read_buf;
    let buffered = read_past.iter().any(|byte| !matches!(byte, b'\r' | b'\n'));
    if in_order {
        let rest = if exchange.unread() || buffered {
            Rest::Unread
        } else {
            Rest::Read
        };
        finish(io.io, &io.tail, rest).await;
    }
}

// Sends what is left of the last answer and shuts down. Closing a socket with
// bytes still to receive resets it, which can cut an answer still on its way, so
// what the peer may still send is read: beside the answer, because a peer may
// take none of it before its upload is away, and for a bounded time behind it.
// Beside the answer it is read without a bound, as Hyper reads an upload: the
// answer's end gives one, and the forced close ends a peer that takes none.
async fn finish<I: AsyncRead + AsyncWrite + Unpin>(io: I, tail: &[u8], rest: Rest) {
    let (mut read, mut write) = tokio::io::split(io);
    let mut beside = u64::MAX;
    tokio::select! {
        biased;
        _ = async {
            write.write_all(tail).await?;
            // A listener's own wrapper can wait for the flush of a last answer.
            write.flush().await?;
            write.shutdown().await
        } => {}
        () = async {
            discard(&mut read, &mut beside).await;
            std::future::pending().await
        } => {}
    }
    let mut left = DISCARD_BYTES;
    if rest == Rest::Read {
        // One turn lets the runtime see what waits. One poll takes it; no timer,
        // which would hold a finished download for its next tick.
        tokio::task::yield_now().await;
        let mut waiting = pin!(discard(&mut read, &mut left));
        poll_fn(|cx| {
            let _ = waiting.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
    }
    if rest == Rest::Unread || beside < u64::MAX || left < DISCARD_BYTES {
        let _ = tokio::time::timeout(DISCARD_TIME, discard(&mut read, &mut left)).await;
    }
}

async fn discard(io: &mut (impl AsyncRead + Unpin), left: &mut u64) {
    let mut taken = vec![0; 8192];
    while *left > 0 {
        let room = usize::try_from(*left).map_or(taken.len(), |left| left.min(taken.len()));
        match io.read(&mut taken[..room]).await {
            Ok(0) | Err(_) => return,
            Ok(read) => *left -= read as u64,
        }
    }
}

#[cfg(test)]
#[path = "closing_tests.rs"]
mod tests;
