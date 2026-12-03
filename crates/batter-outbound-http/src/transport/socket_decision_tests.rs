//! The decision phase over real loopback sockets, composed from the
//! production pieces: the transport's guard, hyper's HTTP/1 handshake and the
//! decision phase. The client's reads are observed, and the decision is
//! released only after the exchange's own idle read has returned what the
//! peer sent, so each case shows the property itself: an end that read
//! returned before an allow verdict, with no stop ready, leaves the request
//! unsent. A verdict that races the peer, with nothing observed, is the public
//! race test in `tests/decided.rs`.

use super::{
    AsyncRead, AsyncWrite, Context, Gate, Guarded, Pin, Poll, ReadBuf, decision_tests::handoffs,
};
use crate::{DecidedExchange, ResponseLimit, UnsentReason, Verdict, send::decided::decide_on};
use bytes::Bytes;
use http_body_util::Full;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::{future::Future, io, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
    time::{Instant, sleep_until},
};

pub(super) const GRANT: &str = "grant";

pub(super) type Decided = DecidedExchange<&'static str, &'static str>;

/// What the observed side's reads have returned so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// This many bytes and no end.
    Bytes(usize),
    /// End of stream, after this many bytes.
    Ended(usize),
}

impl Seen {
    /// The state after a read that returned `read` bytes into a buffer with
    /// room, where zero is end of stream.
    fn after(self, read: usize) -> Self {
        match (self, read) {
            (Self::Bytes(total), 0) => Self::Ended(total),
            (Self::Bytes(total), more) => Self::Bytes(total + more),
            (ended @ Self::Ended(_), _) => ended,
        }
    }

    /// How many bytes the reads have returned.
    pub(super) fn bytes(self) -> usize {
        match self {
            Self::Bytes(total) | Self::Ended(total) => total,
        }
    }
}

/// A transport whose reads publish what they returned.
pub(super) struct Observed<I> {
    inner: I,
    seen: watch::Sender<Seen>,
}

/// `inner` with its reads observed, and what they return.
pub(super) fn observed<I>(inner: I) -> (Observed<I>, watch::Receiver<Seen>) {
    let (seen, observer) = watch::channel(Seen::Bytes(0));
    (observing(inner, seen), observer)
}

/// `inner` with its reads published through `seen`.
pub(super) fn observing<I>(inner: I, seen: watch::Sender<Seen>) -> Observed<I> {
    Observed { inner, seen }
}

impl<I: AsyncRead + Unpin> AsyncRead for Observed<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let (before, room) = (buf.filled().len(), buf.remaining());
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = poll
            && room > 0
        {
            let read = buf.filled().len() - before;
            this.seen.send_modify(|seen| *seen = seen.after(read));
        }
        poll
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for Observed<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Whether the decision has been asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Asked {
    NotYet,
    Asked,
}

/// A decision that reports being asked and allows once released.
pub(super) struct Released {
    asked: watch::Sender<Asked>,
    release: oneshot::Receiver<()>,
}

/// A decision, a receiver of its asked state, and the sender that allows it.
pub(super) fn released() -> (Released, watch::Receiver<Asked>, oneshot::Sender<()>) {
    let (asked, asked_state) = watch::channel(Asked::NotYet);
    let (allow, release) = oneshot::channel();
    (Released { asked, release }, asked_state, allow)
}

impl Future for Released {
    type Output = Verdict<&'static str, &'static str>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.asked.send_replace(Asked::Asked);
        // Only a sent release, after the observation that authorises it,
        // allows; a dropped sender is a broken fixture, never a verdict.
        match Pin::new(&mut self.release).poll(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Verdict::Allow(GRANT)),
            Poll::Ready(Err(_)) => panic!("the release was dropped without being sent"),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A gate five seconds out that is never cancelled.
pub(super) fn open_gate() -> Gate<impl Fn() -> bool> {
    Gate {
        deadline: Instant::now() + Duration::from_secs(5),
        is_cancelled: || false,
    }
}

pub(super) fn request() -> http::Request<Full<Bytes>> {
    http::Request::builder()
        .uri("/effect")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap()
}

pub(super) fn limit() -> ResponseLimit {
    ResponseLimit::new(1024).unwrap()
}

/// How the peer ends its side while the decision waits.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// It sends FIN and keeps reading.
    Close,
    /// It answers before any request.
    Unsolicited,
}

const EARLY_ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";

/// Decide over plain TCP while the peer ends its side by `ending`, releasing
/// the decision only once the client's idle read has returned that end.
/// Returns the outcome and every byte the peer received.
async fn allowed_after(ending: Ending) -> (Decided, Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let gate = open_gate();
    let (decision, mut asked, allow) = released();
    let tcp = TcpStream::connect(address).await.unwrap();
    let (io, mut seen) = observed(Guarded {
        inner: tcp,
        gate: &gate,
    });
    let client = async {
        let connected = http1::handshake(TokioIo::new(io)).await.unwrap();
        let timer = sleep_until(gate.deadline);
        let cancelled = std::future::pending::<()>();
        tokio::pin!(timer, cancelled);
        decide_on(
            connected,
            request(),
            &gate,
            limit(),
            timer,
            cancelled,
            |_| Ok(((), decision)),
        )
        .await
    };
    let peer = async {
        let (mut peer, _) = listener.accept().await.unwrap();
        asked
            .wait_for(|asked| *asked == Asked::Asked)
            .await
            .unwrap();
        match ending {
            Ending::Close => {
                peer.shutdown().await.unwrap();
                seen.wait_for(|seen| matches!(seen, Seen::Ended(_)))
                    .await
                    .unwrap();
            }
            Ending::Unsolicited => {
                peer.write_all(EARLY_ANSWER).await.unwrap();
                seen.wait_for(|seen| seen.bytes() > 0).await.unwrap();
            }
        }
        allow.send(()).unwrap();
        // Everything the client sends until it closes the connection.
        let mut received = Vec::new();
        let _ = peer.read_to_end(&mut received).await;
        received
    };
    tokio::join!(client, peer)
}

/// A FIN or an early answer that the exchange's own idle read returned before
/// the verdict leaves the allowed request unsent, with no request byte at the
/// peer.
#[tokio::test(flavor = "current_thread")]
async fn an_end_the_idle_read_returned_leaves_the_allowed_request_unsent() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for ending in [Ending::Close, Ending::Unsolicited] {
            let before = handoffs();
            let (outcome, received) = allowed_after(ending).await;
            assert!(
                matches!(&outcome, DecidedExchange::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                "{ending:?}: {outcome:?}"
            );
            assert_eq!(outcome.label(), "allowed_unsent.connection_ended");
            assert_eq!(
                handoffs(),
                before,
                "{ending:?}: an unsent exchange called send_request"
            );
            assert!(
                received.is_empty(),
                "{ending:?}: {} request bytes reached the peer",
                received.len()
            );
        }
    })
    .await
    .expect("bounded socket decision");
}
