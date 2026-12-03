//! Teardown of the decision phase. The exchange keeps the decision future and
//! its scope until the request is queued on the connection, and every way out
//! ends the scope before it destroys the decision future.

use super::*;
use std::sync::mpsc;

/// Application cleanup that outlasts the exchange budget, such as a
/// destructor that blocks.
struct SlowCleanup;

impl Drop for SlowCleanup {
    fn drop(&mut self) {
        jump(BUDGET + Duration::from_millis(1));
    }
}

/// A decision that allows at once and runs its cleanup when it is dropped.
struct AllowThenClean(SlowCleanup);

impl Future for AllowThenClean {
    type Output = Choice;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Choice> {
        Poll::Ready(Verdict::Allow(GRANT))
    }
}

/// Run the decision phase on a fresh guarded connection with `start` until it
/// ends, returning the outcome, `send_request` calls made, and bytes written.
async fn decided_with<S, D>(start: impl FnOnce(Instant) -> (S, D)) -> (Decided, usize, Vec<u8>)
where
    D: Future<Output = Choice>,
{
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (stream, peer) = tokio::io::duplex(4096);
    let guarded = crate::transport::Guarded {
        inner: stream,
        gate: &gate,
    };
    let connection = http1::handshake(TokioIo::new(guarded)).await.unwrap();
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let before = HANDOFFS.with(std::cell::Cell::get);
    let outcome = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |deadline| Ok(start(deadline)),
    )
    .await;
    let handoffs = HANDOFFS.with(std::cell::Cell::get) - before;
    (outcome, handoffs, written(peer).await)
}

#[tokio::test(start_paused = true)]
async fn the_decision_and_its_scope_are_dropped_only_after_the_handoff() {
    // Each cleanup moves the clock past the exchange deadline. Run between
    // the verdict and the gate, it would leave the allowed request unsent.
    // Run after the handoff, `send_request` is queued once, and the guarded
    // transport prevents any request byte from being written past the deadline.
    let in_the_decision = decided_with(|_| ((), AllowThenClean(SlowCleanup))).await;
    let in_the_scope = decided_with(|_| (SlowCleanup, ready(Verdict::Allow(GRANT)))).await;
    for (outcome, handoffs, received) in [in_the_decision, in_the_scope] {
        assert!(
            matches!(
                outcome,
                Decided::Handed(GRANT, Handed::Unknown(UnknownReason::Deadline))
            ),
            "{outcome:?}"
        );
        assert_eq!(handoffs, 1, "the request was not queued before teardown");
        assert!(
            received.is_empty(),
            "the guarded transport wrote past the teardown-expired deadline: {:?}",
            String::from_utf8_lossy(&received)
        );
    }
}

/// When the peer closes while the decision is pending, the finished connection
/// is dropped immediately rather than retained until the decision completes,
/// so the peer observes EOF while the decision is still pending.
#[tokio::test(start_paused = true)]
async fn a_finished_idle_connection_is_dropped_while_the_decision_is_pending() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, mut peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| Ok(((), pending::<Choice>())),
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    peer.shutdown().await.unwrap();
    // This poll drives the idle connection to completion and drops it while
    // the decision stays pending.
    assert!(
        poll_once(exchange.as_mut()).await.is_pending(),
        "peer close alone ended the pending decision"
    );
    // Because the connection was dropped at Driver::Finished, the peer's read
    // half immediately sees EOF on a single poll even though `exchange` is
    // still alive. Polling once fails fast instead of hanging on a regression.
    let mut buf = [0u8; 16];
    let read = peer.read(&mut buf);
    tokio::pin!(read);
    let read = poll_once(read).await;
    assert!(
        matches!(read, Poll::Ready(Ok(0))),
        "the finished connection was not dropped immediately: {read:?}"
    );
    // Keep `exchange` live past the EOF check above.
    assert!(
        poll_once(exchange.as_mut()).await.is_pending(),
        "the decision should still be pending"
    );
}

/// What the decision's scope and future recorded, in order, each with the
/// wakes of the exchange's waker so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    /// The decision returned its verdict.
    Verdict(usize),
    /// The scope ended.
    ScopeEnded(usize),
    /// The decision future was destroyed.
    DecisionDestroyed(usize),
}

impl Mark {
    fn kind(self) -> &'static str {
        match self {
            Self::Verdict(_) => "verdict",
            Self::ScopeEnded(_) => "scope ended",
            Self::DecisionDestroyed(_) => "decision destroyed",
        }
    }
}

/// Sends marks stamped with the current wake count.
#[derive(Clone)]
struct Recorder {
    marks: mpsc::Sender<Mark>,
    wakes: Arc<Wakes>,
}

impl Recorder {
    fn mark(&self, mark: fn(usize) -> Mark) {
        let wakes = self.wakes.0.load(Ordering::SeqCst);
        self.marks.send(mark(wakes)).unwrap();
    }
}

/// A scope that records when it ends.
struct RecordedScope(Recorder);

impl Drop for RecordedScope {
    fn drop(&mut self) {
        self.0.mark(Mark::ScopeEnded);
    }
}

/// How a recorded decision answers its first poll.
#[derive(Clone, Copy, Debug)]
enum Reply {
    Allow,
    Refuse,
    Never,
}

/// A decision that records its verdict and its destruction.
struct RecordedDecision {
    recorder: Recorder,
    reply: Reply,
}

impl Future for RecordedDecision {
    type Output = Choice;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Choice> {
        let verdict = match self.reply {
            Reply::Allow => Verdict::Allow(GRANT),
            Reply::Refuse => Verdict::Refuse(REFUSAL),
            Reply::Never => return Poll::Pending,
        };
        self.recorder.mark(Mark::Verdict);
        Poll::Ready(verdict)
    }
}

impl Drop for RecordedDecision {
    fn drop(&mut self) {
        self.recorder.mark(Mark::DecisionDestroyed);
    }
}

fn recorded(recorder: Recorder, reply: Reply) -> (RecordedScope, RecordedDecision) {
    let scope = RecordedScope(recorder.clone());
    (scope, RecordedDecision { recorder, reply })
}

/// Queuing the request wakes the connection's request receiver, which the
/// idle read registered with the exchange's waker. Polled with a counting
/// waker, the handoff therefore shows as one more wake, and both cleanups
/// must come after it, the scope's first.
#[tokio::test(start_paused = true)]
async fn the_request_is_queued_before_the_scope_ends_and_then_the_decision_is_destroyed() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, _peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
    let (marks, recorded_marks) = mpsc::channel();
    let recorder = Recorder {
        marks,
        wakes: wakes.clone(),
    };
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| Ok(recorded(recorder, Reply::Allow)),
    );
    tokio::pin!(exchange);
    let waker = Waker::from(wakes);
    let poll = exchange.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(poll.is_pending(), "the exchange ended at the handoff");
    let marks: Vec<Mark> = recorded_marks.try_iter().collect();
    let &[
        Mark::Verdict(verdict),
        Mark::ScopeEnded(scope),
        Mark::DecisionDestroyed(decision),
    ] = marks.as_slice()
    else {
        panic!("not verdict, scope, decision: {marks:?}");
    };
    assert!(
        scope > verdict,
        "the scope ended before the handoff: {marks:?}"
    );
    assert!(
        decision > verdict,
        "the decision was destroyed before the handoff: {marks:?}"
    );
}

/// Which stop is ready before an allow verdict arrives.
#[derive(Clone, Copy, Debug)]
enum StoppedBy {
    Deadline,
    Cancellation,
}

/// An allow verdict that arrives once the exchange has stopped is reported and
/// never handed off: the request is not even queued. Queuing it would wake the
/// connection's request receiver, which the idle read registered with this
/// counting waker, between the verdict and the end of the scope, as the
/// handoff test above shows.
#[tokio::test(start_paused = true)]
async fn an_allow_verdict_after_a_stop_never_queues_the_request() {
    for (stop, label) in [
        (StoppedBy::Deadline, "allowed_unsent.deadline"),
        (StoppedBy::Cancellation, "allowed_unsent.cancelled"),
    ] {
        let cancel = AtomicBool::new(false);
        let gate = gate(&cancel);
        let (connection, peer) = idle().await;
        let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
        let (marks, recorded_marks) = mpsc::channel();
        let recorder = Recorder {
            marks,
            wakes: wakes.clone(),
        };
        let handoffs = HANDOFFS.with(std::cell::Cell::get);
        let outcome = {
            let timer = sleep_until(gate.deadline);
            let cancelled = cancellation(&cancel);
            tokio::pin!(timer, cancelled);
            let exchange = decide_on(
                connection,
                request(),
                &gate,
                limit(),
                timer,
                cancelled,
                |_| {
                    match stop {
                        StoppedBy::Deadline => jump(BUDGET),
                        StoppedBy::Cancellation => cancel.store(true, Ordering::SeqCst),
                    }
                    Ok(recorded(recorder, Reply::Allow))
                },
            );
            tokio::pin!(exchange);
            let waker = Waker::from(wakes);
            let Poll::Ready(outcome) = exchange.as_mut().poll(&mut Context::from_waker(&waker))
            else {
                panic!("{stop:?}: a stopped exchange kept deciding");
            };
            outcome
        };
        assert_eq!(outcome.label(), label, "{stop:?}: {outcome:?}");
        let marks: Vec<Mark> = recorded_marks.try_iter().collect();
        let &[
            Mark::Verdict(verdict),
            Mark::ScopeEnded(scope),
            Mark::DecisionDestroyed(_),
        ] = marks.as_slice()
        else {
            panic!("{stop:?}: not verdict, scope, decision: {marks:?}");
        };
        assert_eq!(
            scope, verdict,
            "{stop:?}: the request was queued after the verdict: {marks:?}"
        );
        assert_eq!(
            HANDOFFS.with(std::cell::Cell::get),
            handoffs,
            "{stop:?}: called send_request"
        );
        assert!(
            written(peer).await.is_empty(),
            "{stop:?}: a stopped exchange wrote"
        );
    }
}

/// How the decision phase is left without a handoff.
#[derive(Clone, Copy, Debug)]
enum Exit {
    /// The decision refuses.
    Refusal,
    /// The exchange deadline passes while the decision is pending.
    Deadline,
    /// An allow verdict arrives after the exchange deadline.
    LateAllow,
    /// The exchange is dropped while the decision is pending.
    Dropped,
}

/// The kinds of marks recorded when the decision phase is left by `exit`.
async fn teardown_by(exit: Exit) -> Vec<&'static str> {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, _peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let (marks, recorded_marks) = mpsc::channel();
    let recorder = Recorder {
        marks,
        wakes: Arc::new(Wakes(AtomicUsize::new(0))),
    };
    let reply = match exit {
        Exit::Refusal => Reply::Refuse,
        Exit::Deadline | Exit::Dropped => Reply::Never,
        Exit::LateAllow => Reply::Allow,
    };
    {
        let exchange = decide_on(
            connection,
            request(),
            &gate,
            limit(),
            timer,
            cancelled,
            |_| {
                if matches!(exit, Exit::LateAllow) {
                    jump(BUDGET);
                }
                Ok(recorded(recorder, reply))
            },
        );
        tokio::pin!(exchange);
        match exit {
            Exit::Refusal | Exit::Deadline => {
                let outcome = exchange.await;
                assert!(outcome.proves_unsent(), "{exit:?}: {outcome:?}");
            }
            Exit::LateAllow => {
                let outcome = exchange.await;
                assert_eq!(outcome.label(), "allowed_unsent.deadline", "{outcome:?}");
            }
            Exit::Dropped => {
                assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
                // Leaving this block drops the exchange while it decides.
            }
        }
    }
    recorded_marks.try_iter().map(Mark::kind).collect()
}

#[tokio::test(start_paused = true)]
async fn every_exit_without_a_handoff_ends_the_scope_before_destroying_the_decision() {
    let answered = ["verdict", "scope ended", "decision destroyed"];
    let unanswered = ["scope ended", "decision destroyed"];
    for (exit, expected) in [
        (Exit::Refusal, &answered[..]),
        (Exit::Deadline, &unanswered[..]),
        (Exit::LateAllow, &answered[..]),
        (Exit::Dropped, &unanswered[..]),
    ] {
        assert_eq!(teardown_by(exit).await, expected, "{exit:?}");
    }
}
