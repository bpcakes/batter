//! An answered decision under Tokio's cooperative budget: the deferral only
//! reads whether budget is left, so a decision that needs the last unit
//! still gets it.

use super::*;
use tokio::task::coop::{consume_budget, has_budget_remaining};

/// Tokio 1.54.1 gives every task poll 128 units of budget (task/coop/mod.rs,
/// `Budget::initial`).
const TASK_BUDGET: usize = 128;

/// Other work leaves the exchange one unit of budget on every poll, and the
/// decision is a Tokio oneshot that already holds Allow. The deferral only
/// reads whether budget is left and spends none, so the oneshot, which checks
/// the budget before its value, gets that unit and the request is handed off
/// before the clock moves. A check that spent the unit itself would starve
/// the decision until the deadline.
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
            // A fresh task budget, of which other work spends all but a unit.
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

/// A poll that comes with no budget left defers the decision without
/// stranding the exchange: the task is woken for another poll, although the
/// idle connection is quiet, the decision is not polled and the timer is far
/// away. The idle read and the deferral's `poll_proceed` both register that
/// wake when the budget is spent.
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
    // The scheduler wakes deferred wakers when this task yields.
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
