//! The decision phase under Tokio's cooperative budget: a decision that spends
//! it, a task that leaves the exchange none, a decision ready at a stop with
//! the budget spent, and a delivered end read before the decision can allow a
//! handoff.

use super::*;
use tokio::task::coop::{consume_budget, has_budget_remaining};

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
        |_| ((), spend_every_budget()),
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
        |_| ((), pending::<Choice>()),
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
        ((), decision)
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
        ((), decision)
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
