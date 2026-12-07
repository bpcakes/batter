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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    Bytes(usize),
    Ended(usize),
}

impl Seen {
    fn after(self, read: usize) -> Self {
        match (self, read) {
            (Self::Bytes(total), 0) => Self::Ended(total),
            (Self::Bytes(total), more) => Self::Bytes(total + more),
            (ended @ Self::Ended(_), _) => ended,
        }
    }

    pub(super) fn bytes(self) -> usize {
        match self {
            Self::Bytes(total) | Self::Ended(total) => total,
        }
    }
}

pub(super) struct Observed<I> {
    inner: I,
    seen: watch::Sender<Seen>,
}

pub(super) fn observed<I>(inner: I) -> (Observed<I>, watch::Receiver<Seen>) {
    let (seen, observer) = watch::channel(Seen::Bytes(0));
    (observing(inner, seen), observer)
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Asked {
    NotYet,
    Asked,
}

pub(super) struct Released {
    asked: watch::Sender<Asked>,
    release: oneshot::Receiver<()>,
}

pub(super) fn released() -> (Released, watch::Receiver<Asked>, oneshot::Sender<()>) {
    let (asked, asked_state) = watch::channel(Asked::NotYet);
    let (allow, release) = oneshot::channel();
    (Released { asked, release }, asked_state, allow)
}

impl Future for Released {
    type Output = Verdict<&'static str, &'static str>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.asked.send_replace(Asked::Asked);
        match Pin::new(&mut self.release).poll(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Verdict::Allow(GRANT)),
            Poll::Ready(Err(_)) => panic!("the release was dropped without being sent"),
            Poll::Pending => Poll::Pending,
        }
    }
}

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

#[derive(Clone, Copy, Debug)]
enum Ending {
    Close,
    Unsolicited,
}

const EARLY_ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";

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
        let mut received = Vec::new();
        let _ = peer.read_to_end(&mut received).await;
        received
    };
    tokio::join!(client, peer)
}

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
