//! The decided path under Tokio's cooperative budget: a stalled setup and a
//! pending decision that a task without budget still stops, a deadline that
//! passes while the stop sources are polled, a decision ready at a stop with
//! the budget spent, and a delivered end read before the decision can allow a
//! handoff, also when the read itself spends the budget.

use super::*;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    task::coop::{consume_budget, has_budget_remaining, poll_proceed},
};

/// A decision that never completes and spends the whole budget of every poll,
/// as a loop over an always-ready channel would.
async fn spend_every_budget() -> Choice {
    loop {
        consume_budget().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_decision_that_spends_the_budget_is_still_stopped_at_the_deadline() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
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
        |_| Ok(((), spend_every_budget())),
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    assert!(!has_budget_remaining(), "the decision left budget");
    advance(BUDGET).await;
    // The timer cannot report the deadline with the budget spent; the gate can.
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a decision that spent the budget outlived the deadline");
    };
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

/// An exchange that is only ever polled after other work spent the task's
/// budget still stops at its deadline: once the gate has stopped it asks the
/// pending decision and reads the stops itself, rather than waiting for a poll
/// with budget.
#[tokio::test(start_paused = true)]
async fn an_exchange_polled_without_budget_still_stops_at_the_deadline() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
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
    advance(BUDGET).await;
    while has_budget_remaining() {
        consume_budget().await;
    }
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a poll without budget did not stop at the deadline");
    };
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

/// Which stop is ready when the exchange is next polled.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Deadline,
    Cancellation,
}

/// The exchange's poll with `stop` ready and the task's budget spent, after
/// a decision that answers `verdict` on its second poll without using the
/// budget.
async fn ready_at_a_stop_without_budget(verdict: Choice, stop: Stop) -> Decided {
    // Start from a task poll with its whole budget, so the first poll below
    // asks the decision.
    tokio::task::yield_now().await;
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, _peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let start = move |_| {
        let decision = async move {
            tokio::task::yield_now().await;
            verdict
        };
        Ok(((), decision))
    };
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        start,
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    match stop {
        Stop::Deadline => advance(BUDGET).await,
        Stop::Cancellation => cancel.store(true, Ordering::SeqCst),
    }
    while has_budget_remaining() {
        consume_budget().await;
    }
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("{stop:?}: the stop did not end the exchange");
    };
    outcome
}

/// A stop does not hide a decision that is ready in the same poll, even with
/// the task's budget spent: once the gate has stopped no handoff can follow,
/// so the exchange asks the decision and reports its verdict.
#[tokio::test(start_paused = true)]
async fn with_the_budget_spent_a_decision_ready_at_a_stop_is_still_reported() {
    for (stop, allowed) in [
        (Stop::Deadline, "allowed_unsent.deadline"),
        (Stop::Cancellation, "allowed_unsent.cancelled"),
    ] {
        let outcome = ready_at_a_stop_without_budget(Verdict::Allow(GRANT), stop).await;
        assert_eq!(outcome.label(), allowed, "{stop:?}: {outcome:?}");
        let outcome = ready_at_a_stop_without_budget(Verdict::Refuse(REFUSAL), stop).await;
        assert!(
            matches!(outcome, Decided::Refused(REFUSAL, _)),
            "{stop:?}: {outcome:?}"
        );
    }
}

/// Whether the task's cooperative budget is spent when the exchange is next
/// polled.
#[derive(Clone, Copy, Debug)]
enum Budget {
    Left,
    Spent,
}

/// The peer ends its side while the decision is pending, and the decision is
/// ready to allow when the exchange is next polled with `budget`.
async fn allowed_after_the_peer_ended(budget: Budget) -> (Decided, Vec<u8>) {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, mut peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    // Pending once, then allows, without using the budget itself.
    let start = |_| {
        let decision = async {
            tokio::task::yield_now().await;
            Verdict::Allow(GRANT)
        };
        Ok(((), decision))
    };
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        start,
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    // Delivered: the next read of the client's half returns the end.
    peer.shutdown().await.unwrap();
    match budget {
        Budget::Left => {}
        Budget::Spent => {
            while has_budget_remaining() {
                consume_budget().await;
            }
        }
    }
    let outcome = exchange.await;
    (outcome, written(peer).await)
}

/// Tokio's read stops at a spent budget without looking at the delivered end.
/// The exchange then yields instead of asking the decision, so the next poll
/// reads the end first and the allowed request is not handed off.
#[tokio::test(start_paused = true)]
async fn a_spent_budget_defers_the_decision_until_a_delivered_end_is_read() {
    for budget in [Budget::Left, Budget::Spent] {
        let (outcome, received) = allowed_after_the_peer_ended(budget).await;
        assert!(
            matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
            "{budget:?}: {outcome:?}"
        );
        assert!(received.is_empty(), "{budget:?}: an unsent exchange wrote");
    }
}

/// Which stop ends a setup that never completes.
#[derive(Clone, Copy, Debug)]
enum SetupStop {
    Cancellation,
    ConnectTimeout,
    Deadline,
    /// The connect deadline and the exchange deadline have both passed.
    Both,
}

/// A setup that never completes, composed as `run` composes it, polled once
/// with budget and once more with the task's budget spent after `stop`.
/// Returns that poll and the decision's invocations.
async fn stalled_setup_without_budget(stop: SetupStop) -> (Poll<Decided>, usize) {
    // Start from a task poll with its whole budget.
    tokio::task::yield_now().await;
    let cancel = AtomicBool::new(false);
    let invoked = AtomicUsize::new(0);
    let gate = gate(&cancel);
    let connect = match stop {
        SetupStop::Deadline => BUDGET * 2,
        SetupStop::Cancellation | SetupStop::ConnectTimeout | SetupStop::Both => CONNECT,
    };
    let connect_deadline = Instant::now() + connect;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let (gate, invocations) = (&gate, &invoked);
    let exchange = async move {
        let setup = await_setup(
            pending::<io::Result<Idle>>(),
            gate,
            connect_deadline,
            timer.as_mut(),
            cancelled.as_mut(),
        );
        let established = setup_or_stop(setup, gate, connect_deadline).await;
        let start = |_| {
            invocations.fetch_add(1, Ordering::SeqCst);
            Ok(((), ready(Verdict::Refuse(REFUSAL))))
        };
        after_setup(
            established,
            request(),
            gate,
            limit(),
            timer,
            cancelled,
            start,
        )
        .await
    };
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    match stop {
        SetupStop::Cancellation => cancel.store(true, Ordering::SeqCst),
        SetupStop::ConnectTimeout => advance(CONNECT).await,
        SetupStop::Deadline | SetupStop::Both => advance(BUDGET).await,
    }
    while has_budget_remaining() {
        consume_budget().await;
    }
    let outcome = poll_once(exchange.as_mut()).await;
    (outcome, invoked.load(Ordering::SeqCst))
}

/// The setup wait's `tokio::select!` polls no branch without budget, so a
/// task that leaves the exchange none would keep a stalled setup forever. The
/// decided setup wait reads its stops directly instead: cancellation, then the
/// exchange deadline, then the connect deadline.
#[tokio::test(start_paused = true)]
async fn a_stalled_setup_polled_without_budget_still_stops() {
    for (stop, label) in [
        (SetupStop::Cancellation, "not_asked.cancelled"),
        (SetupStop::ConnectTimeout, "not_asked.connect_timeout"),
        (SetupStop::Deadline, "not_asked.deadline"),
        (SetupStop::Both, "not_asked.deadline"),
    ] {
        let (outcome, invoked) = stalled_setup_without_budget(stop).await;
        let Poll::Ready(outcome) = outcome else {
            panic!("{stop:?}: the stop was not seen without budget");
        };
        assert_eq!(outcome.label(), label, "{stop:?}: {outcome:?}");
        assert_eq!(invoked, 0, "{stop:?}: asked during setup");
    }
}

/// A deadline that passes while the stop sources are polled, after a decision
/// that spent the budget, ends that poll: the timer cannot report it without
/// budget, so the gate is read after the timer.
#[tokio::test(start_paused = true)]
async fn a_deadline_passing_while_the_stops_are_polled_ends_that_poll() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    // Polled after the decision and before the timer: the deadline passes
    // here, and the gate read after both polls sees it.
    let cancelled = poll_fn(|_| {
        jump(BUDGET);
        Poll::<()>::Pending
    });
    tokio::pin!(timer, cancelled);
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| Ok(((), spend_every_budget())),
    );
    tokio::pin!(exchange);
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a deadline passing while the stops were polled was not seen in that poll");
    };
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

/// How far a modelled TLS session has read on an idle connection.
#[derive(Clone, Copy, Debug)]
enum Session {
    /// Post-handshake records that yield no plaintext are waiting.
    Records,
    /// Only the peer's close, delivered behind them, remains.
    Close,
}

/// A connection that models tokio-rustls's read loop on an idle connection:
/// records that yield no plaintext are read for as long as the task's budget
/// lasts, and the close queued behind them needs one more read. Writes are
/// counted.
struct RecordsThenClose {
    session: Session,
    written: Arc<AtomicUsize>,
}

impl AsyncRead for RecordsThenClose {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Session::Records = self.session {
            while let Poll::Ready(record) = poll_proceed(cx) {
                record.made_progress();
            }
            self.session = Session::Close;
        }
        let close = std::task::ready!(poll_proceed(cx));
        close.made_progress();
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for RecordsThenClose {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.written.fetch_add(bytes.len(), Ordering::SeqCst);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The idle read itself can spend the budget on records before it reaches a
/// close that was already delivered, so the budget check follows the read: the
/// exchange yields instead of asking, and the next poll reads the close.
#[tokio::test(start_paused = true)]
async fn a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read() {
    tokio::task::yield_now().await;
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let written = Arc::new(AtomicUsize::new(0));
    let session = RecordsThenClose {
        session: Session::Records,
        written: written.clone(),
    };
    let connection = http1::handshake(TokioIo::new(session)).await.unwrap();
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let invoked = AtomicBool::new(false);
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| {
            invoked.store(true, Ordering::SeqCst);
            Ok(((), ready(Verdict::Allow(GRANT))))
        },
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending());
    assert!(
        !invoked.load(Ordering::SeqCst),
        "factory ran before the yield"
    );
    let outcome = exchange.await;
    assert!(
        matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
        "{outcome:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        0,
        "request bytes were written"
    );
}

/// Once the exchange has read the peer's end, a poll without budget needs no
/// read, so a ready verdict is still taken in that poll: the deferral applies
/// only while the connection runs.
#[tokio::test(start_paused = true)]
async fn after_the_end_is_read_a_poll_without_budget_still_takes_the_verdict() {
    tokio::task::yield_now().await;
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, mut peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    // Delivered before the first poll, which reads it while the decision waits.
    peer.shutdown().await.unwrap();
    let start = |_| {
        let decision = async {
            tokio::task::yield_now().await;
            Verdict::Allow(GRANT)
        };
        Ok(((), decision))
    };
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        start,
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    while has_budget_remaining() {
        consume_budget().await;
    }
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a poll without budget deferred a verdict that needed no read");
    };
    assert!(
        matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
        "{outcome:?}"
    );
    assert!(written(peer).await.is_empty(), "an unsent exchange wrote");
}
