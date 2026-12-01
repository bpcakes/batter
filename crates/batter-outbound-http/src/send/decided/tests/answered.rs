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
        let start = move |_| ((), async move { answered.await.unwrap() });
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
