use super::*;
use tokio::task::coop::{consume_budget, has_budget_remaining};

const TASK_BUDGET: usize = 128;

#[tokio::test(start_paused = true)]
async fn a_decision_already_answered_is_handed_off_with_one_unit_of_budget() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
    let (answer, answered) = tokio::sync::oneshot::channel();
    answer.send(Choice::Allow(GRANT)).unwrap();
    {
        let timer = sleep_until(gate.deadline);
        let cancelled = cancellation(&cancel);
        tokio::pin!(timer, cancelled);
        let start = move |_| Ok(((), async move { answered.await.unwrap() }));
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
        for _ in 0..4 {
            tokio::task::yield_now().await;
            for _ in 1..TASK_BUDGET {
                consume_budget().await;
            }
            assert!(has_budget_remaining(), "no unit left for the exchange");
            let _ = poll_once(exchange.as_mut()).await;
        }
    }
    let received = written(peer).await;
    assert!(
        received.starts_with(b"GET /effect HTTP/1.1\r\n"),
        "the answered decision was starved: {:?}",
        String::from_utf8_lossy(&received)
    );
}

#[tokio::test(start_paused = true)]
async fn a_poll_without_budget_defers_and_arranges_the_next_poll() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, _peer) = idle().await;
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
        |_| Ok(((), ready(Choice::Allow(GRANT)))),
    );
    tokio::pin!(exchange);
    let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
    let waker = Waker::from(wakes.clone());
    let before = super::super::HANDOFFS.with(std::cell::Cell::get);
    starve().await;
    let first = exchange.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(first.is_pending(), "asked without budget");
    assert_eq!(
        super::super::HANDOFFS.with(std::cell::Cell::get),
        before,
        "handed off without budget"
    );
    tokio::task::yield_now().await;
    assert!(
        wakes.0.load(Ordering::SeqCst) > 0,
        "the deferring poll arranged no next poll"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_initial_idle_yield_leaves_the_factory_unasked() {
    for reason in [StartRefusal::Cancelled, StartRefusal::DeadlineTooClose] {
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
            |_| -> Result<((), std::future::Ready<Choice>), StartRefusal> {
                panic!("factory invoked: {reason:?}")
            },
        );
        tokio::pin!(exchange);
        starve().await;
        assert!(poll_once(exchange.as_mut()).await.is_pending());
        match reason {
            StartRefusal::Cancelled => cancel.store(true, Ordering::SeqCst),
            StartRefusal::DeadlineTooClose => advance(BUDGET).await,
        }
        let outcome = exchange.await;
        assert!(
            matches!(&outcome, Decided::NotAsked(NotAsked::NotStarted(stop)) if stop.reason() == reason),
            "{outcome:?}"
        );
        assert!(written(peer).await.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_detected_while_starting_the_decision_returns_not_asked() {
    for reason in [StartRefusal::Cancelled, StartRefusal::DeadlineTooClose] {
        let cancel = AtomicBool::new(false);
        let gate = gate(&cancel);
        let (connection, peer) = idle().await;
        let timer = sleep_until(gate.deadline);
        let cancelled = cancellation(&cancel);
        tokio::pin!(timer, cancelled);
        let before = super::super::HANDOFFS.with(std::cell::Cell::get);
        let outcome = decide_on(
            connection,
            request(),
            &gate,
            limit(),
            timer,
            cancelled,
            |_| -> Result<((), std::future::Ready<Choice>), StartRefusal> { Err(reason) },
        )
        .await;
        assert!(
            matches!(&outcome, Decided::NotAsked(NotAsked::NotStarted(stop)) if stop.reason() == reason),
            "{outcome:?}"
        );
        assert_eq!(super::super::HANDOFFS.with(std::cell::Cell::get), before);
        assert!(written(peer).await.is_empty());
    }
}
