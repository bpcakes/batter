//! A connection that ends while the decision runs, through a read or a failed
//! flush: before the verdict's poll it leaves the allowed request unsent, a
//! stop still outranks it, and an end that arrives during the verdict's own
//! poll, after its idle read, does not prevent the handoff.

use super::*;

#[derive(Clone, Copy, Debug)]
enum Ending {
    /// The peer closes its sending side.
    Close,
    /// The peer sends a response before any request.
    Unsolicited,
}

/// When the verdict arrives relative to the end of the connection.
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// The exchange is polled at least once between the end and the verdict.
    AfterAnotherPoll,
    /// The end and the verdict are both ready at the same poll.
    InTheSamePoll,
}

/// The connection ends while the decision is pending, then it answers.
async fn connection_ending_while_deciding(
    ending: Ending,
    timing: Answer,
    verdict: Choice,
) -> (Decided, Vec<u8>) {
    let (answer, answers) = oneshot::channel();
    deciding!(answered_by(answers) => exchange, _cancel, mut peer);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    match ending {
        Ending::Close => peer.shutdown().await.unwrap(),
        Ending::Unsolicited => {
            let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
            peer.write_all(reply).await.unwrap();
        }
    }
    match timing {
        Answer::AfterAnotherPoll => {
            let pending = poll_once(exchange.as_mut()).await.is_pending();
            assert!(pending, "the end alone decided");
        }
        Answer::InTheSamePoll => {}
    }
    answer.send(verdict).unwrap();
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("{ending:?}: the verdict did not end the exchange");
    };
    (outcome, written(peer).await)
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_ended_while_deciding_is_unsent_not_unknown() {
    for ending in [Ending::Close, Ending::Unsolicited] {
        for timing in [Answer::AfterAnotherPoll, Answer::InTheSamePoll] {
            let allow = Verdict::Allow(GRANT);
            let before = handoffs();
            let (outcome, received) = connection_ending_while_deciding(ending, timing, allow).await;
            assert!(
                matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                "{ending:?}, {timing:?}: {outcome:?}"
            );
            assert_eq!(outcome.label(), "allowed_unsent.connection_ended");
            // On this path hyper has closed the request receiver, so a call to
            // send_request would neither write nor wake: only the count shows it.
            assert_eq!(
                handoffs(),
                before,
                "{ending:?}, {timing:?}: called send_request"
            );
            assert!(received.is_empty(), "{ending:?}: wrote");
            let refuse = Verdict::Refuse(REFUSAL);
            let (refused, received) =
                connection_ending_while_deciding(ending, timing, refuse).await;
            assert!(
                matches!(refused, Decided::Refused(REFUSAL, _)),
                "{refused:?}"
            );
            // The same closed receiver hides a refused request too.
            assert_eq!(
                handoffs(),
                before,
                "{ending:?}, {timing:?}: a refusal called send_request"
            );
            assert!(received.is_empty(), "{ending:?}: wrote");
        }
    }
}

/// After an allow verdict the gate is checked before the connection, so when
/// the exchange has stopped and the connection has ended, the stop is reported.
#[tokio::test(start_paused = true)]
async fn a_stop_is_reported_before_an_ended_connection_after_an_allow_verdict() {
    for stop in [Stop::Deadline, Stop::Cancellation] {
        let before = handoffs();
        let (answer, answers) = oneshot::channel();
        deciding!(answered_by(answers) => exchange, cancel, mut peer);
        assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
        peer.shutdown().await.unwrap();
        answer.send(Verdict::Allow(GRANT)).unwrap();
        match stop {
            Stop::Deadline => advance(BUDGET).await,
            Stop::Cancellation => cancel.store(true, Ordering::SeqCst),
        }
        // The connection's end is observed first in this poll, then the verdict.
        let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
            panic!("{stop:?}: the verdict did not end the exchange");
        };
        let expected = match stop {
            Stop::Deadline => UnsentReason::DeadlineTooClose,
            Stop::Cancellation => UnsentReason::Cancelled,
        };
        assert!(
            matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == expected),
            "{stop:?}: {outcome:?}"
        );
        assert_eq!(
            handoffs(),
            before,
            "{stop:?}: an unsent exchange called send_request"
        );
        assert!(written(peer).await.is_empty(), "{stop:?}: wrote");
    }
}

/// A decision that ends the peer's sending side in its own final poll and
/// allows at once, so the end arrives after that poll's idle read.
struct EndsThePeerThenAllows(DuplexStream);

impl Future for EndsThePeerThenAllows {
    type Output = Choice;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Choice> {
        // A duplex shutdown completes at once.
        match Pin::new(&mut self.0).poll_shutdown(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Verdict::Allow(GRANT)),
            other => panic!("the peer's shutdown did not complete at once: {other:?}"),
        }
    }
}

/// Only the poll's idle read precedes the handoff. An end that arrives during
/// the verdict's own poll, after that read, is not seen, and the allowed
/// request is handed off. Another poll of the connection between the verdict
/// and the handoff would read the end and report the request unsent.
#[tokio::test(start_paused = true)]
async fn an_end_arriving_during_the_verdicts_poll_is_not_read_before_the_handoff() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (stream, peer) = tokio::io::duplex(4096);
    let connected = connect(stream, &gate).await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let before = handoffs();
    let outcome = decide_on(
        connected,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        move |_| Ok(((), EndsThePeerThenAllows(peer))),
    )
    .await;
    assert!(matches!(outcome, Decided::Handed(GRANT, _)), "{outcome:?}");
    assert_eq!(handoffs(), before + 1, "not one send_request call");
}

/// Whether the transport below the guard still works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    Working,
    /// Every flush fails from now on; reads and writes still pass through.
    Broken,
}

/// Duplex I/O whose flush fails once the test breaks its link.
struct BreakableFlush {
    inner: DuplexStream,
    link: Arc<std::sync::Mutex<Link>>,
}

impl AsyncRead for BreakableFlush {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for BreakableFlush {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let link = *self.link.lock().unwrap();
        match link {
            Link::Working => Pin::new(&mut self.inner).poll_flush(cx),
            Link::Broken => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A connection can also fail while its idle read stays pending: here the
/// idle poll's flush fails. The exchange takes the end from the connection
/// future itself, not from a read, so the allowed request is unsent.
#[tokio::test(start_paused = true)]
async fn a_connection_whose_idle_flush_fails_while_deciding_is_unsent() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (stream, peer) = tokio::io::duplex(4096);
    let link = Arc::new(std::sync::Mutex::new(Link::Working));
    let io = BreakableFlush {
        inner: stream,
        link: link.clone(),
    };
    let connected = http1::handshake(TokioIo::new(Guarded {
        inner: io,
        gate: &gate,
    }))
    .await
    .unwrap();
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let (answer, answers) = oneshot::channel();
    let decide = answered_by(answers);
    let before = handoffs();
    let exchange = decide_on(
        connected,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        move |deadline| Ok(((), invoke(decide, deadline))),
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    *link.lock().unwrap() = Link::Broken;
    // The idle poll's read stays pending and its flush fails.
    assert!(
        poll_once(exchange.as_mut()).await.is_pending(),
        "the failure alone decided"
    );
    answer.send(Verdict::Allow(GRANT)).unwrap();
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("the verdict did not end the exchange");
    };
    assert!(
        matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
        "{outcome:?}"
    );
    assert_eq!(handoffs(), before, "an unsent exchange called send_request");
    assert!(written(peer).await.is_empty(), "wrote");
}
