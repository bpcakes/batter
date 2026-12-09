use super::*;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    task::coop::{consume_budget, has_budget_remaining, poll_proceed},
};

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
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a decision that spent the budget outlived the deadline");
    };
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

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

#[derive(Clone, Copy, Debug)]
enum Stop {
    Deadline,
    Cancellation,
}

async fn ready_at_a_stop_without_budget(verdict: Choice, stop: Stop) -> Decided {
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

#[derive(Clone, Copy, Debug)]
enum Budget {
    Left,
    Spent,
}

async fn allowed_after_the_peer_ended(budget: Budget) -> (Decided, Vec<u8>) {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, mut peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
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

#[derive(Clone, Copy, Debug)]
enum SetupStop {
    Cancellation,
    ConnectTimeout,
    Deadline,
    Both,
}

async fn stalled_setup_without_budget(stop: SetupStop) -> (Poll<Decided>, usize) {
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

#[tokio::test(start_paused = true)]
async fn a_deadline_passing_while_the_stops_are_polled_ends_that_poll() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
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

#[derive(Clone, Copy, Debug)]
enum Session {
    Records,
    Close,
}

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

#[tokio::test(start_paused = true)]
async fn after_the_end_is_read_a_poll_without_budget_still_takes_the_verdict() {
    tokio::task::yield_now().await;
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, mut peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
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
