use super::{disabled_supervisor, test_budget, wait_for_queued_report};
use crate::{RuntimeCallbackFailure, RuntimeSettlement, RuntimeShutdownFailure, low_level};
use std::time::Duration;
use tokio::time::{Instant, advance};

#[tokio::test(start_paused = true)]
async fn classification_uses_the_enclosing_clock_even_after_report_delivery() {
    for assuming_owned in [true, false] {
        let supervisor = disabled_supervisor();
        let parent = supervisor.shutdown_handle();
        let registry = supervisor.descendants.clone();
        let prior_at = Instant::now();
        registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "historical",
        });
        advance(Duration::from_secs(1)).await;
        let enclosing = Instant::now();
        registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "boundary",
        });
        let aborted = registry.spawn("observer", std::future::pending::<()>());
        aborted.abort();
        aborted.await.expect_err("the observer was interrupted");
        advance(Duration::from_secs(1)).await;
        let later = Instant::now();
        registry.record_callback(RuntimeCallbackFailure::TimedOut { callback: "later" });
        parent.request_shutdown_since(later);
        let driver = supervisor.shutdown_report(test_budget());
        wait_for_queued_report(&driver).await;
        // Exercise both the queued report and the report already held by its consumer.
        if assuming_owned {
            parent.request_shutdown_since(enclosing);
        }
        let report = driver.await;
        if !assuming_owned {
            parent.request_shutdown_since(enclosing);
        }
        drop(parent);
        // Classification only revisits the inventory captured at the native boundary.
        registry.record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "after_snapshot",
        });
        drop(registry);
        let settlement = if assuming_owned {
            low_level::classify_assuming_owned_callbacks(report)
        } else {
            report.classify()
        };
        let RuntimeSettlement::Unsettled(unsettled) = settlement else {
            panic!("an interruption at the enclosing clock must deny cleanup");
        };
        assert!(matches!(
            unsettled.failure(),
            RuntimeShutdownFailure::CallbackInterrupted {
                callback: "boundary"
            }
        ));
        let report = unsettled.report();
        assert_eq!(report.prior_callback_interruptions(), 1);
        assert_eq!(
            report.latest_prior_callback_interruption_at(),
            Some(prior_at)
        );
        assert_eq!(
            report
                .callback_failures()
                .iter()
                .map(RuntimeCallbackFailure::callback)
                .collect::<Vec<_>>(),
            ["boundary", "later"]
        );
        assert!(
            report
                .descendants()
                .iter()
                .any(|entry| entry.task == "observer" && entry.cancelled_by_abort())
        );
    }
}

#[tokio::test(start_paused = true)]
async fn queued_report_cannot_permit_cleanup_after_a_late_boundary_crosses_its_only_interruption() {
    let supervisor = disabled_supervisor();
    let parent = supervisor.shutdown_handle();
    let boundary = Instant::now();
    supervisor
        .descendants
        .record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "handler",
        });
    advance(Duration::from_secs(1)).await;
    let driver = supervisor.shutdown_report(test_budget());
    wait_for_queued_report(&driver).await;
    parent.request_shutdown_since(boundary);
    drop(parent);
    let RuntimeSettlement::Unsettled(unsettled) =
        low_level::classify_assuming_owned_callbacks(driver.await)
    else {
        panic!("a stop-time interruption must deny the native cleanup permit");
    };
    assert_eq!(unsettled.report().prior_callback_interruptions(), 0);
    assert!(matches!(
        unsettled.failure(),
        RuntimeShutdownFailure::CallbackInterrupted {
            callback: "handler"
        }
    ));
}

#[test]
fn cross_runtime_terminal_harvest_uses_the_captured_clock_for_aborts() {
    let caller = paused_runtime();
    let owner = paused_runtime();
    let (supervisor, cutoff) = owner.block_on(async {
        let supervisor = disabled_supervisor();
        let cutoff = Instant::now() + Duration::from_secs(3);
        advance(Duration::from_secs(5)).await;
        let registry = &supervisor.descendants;
        let first = registry.spawn("first", std::future::pending::<()>());
        first.abort();
        first
            .await
            .expect_err("the owner harvests the first interrupted join");
        let second = registry.spawn("second", std::future::pending::<()>());
        second.abort();
        while !second.is_finished() {
            tokio::task::yield_now().await;
        }
        (supervisor, cutoff)
    });
    let parent = supervisor.shutdown_handle();
    let driver = {
        let _entered = caller.enter();
        assert!(Instant::now() < cutoff);
        supervisor.shutdown_report(test_budget()) // harvests the second join on the caller
    };
    let settlement = owner.block_on(async {
        parent.request_shutdown_since(cutoff);
        low_level::classify_assuming_owned_callbacks(driver.await)
    });
    let RuntimeSettlement::Unsettled(unsettled) = settlement else {
        panic!("both aborts overlapped the enclosing stop and must deny cleanup");
    };
    assert_eq!(unsettled.report().prior_callback_interruptions(), 0);
    let joined = unsettled.report().descendants();
    assert_eq!(
        joined.iter().map(|record| record.task).collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(joined.iter().all(|record| record.cancelled_by_abort()));
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("paused runtime")
}

#[test]
fn cross_runtime_request_preserves_a_strictly_historical_interruption() {
    let caller = paused_runtime();
    let owner = paused_runtime();
    let (supervisor, historical_at, cutoff) = owner.block_on(async {
        let supervisor = disabled_supervisor();
        advance(Duration::from_secs(5)).await;
        let historical_at = Instant::now();
        supervisor
            .descendants
            .record_callback(RuntimeCallbackFailure::TimedOut {
                callback: "handler",
            });
        advance(Duration::from_secs(1)).await;
        (supervisor, historical_at, Instant::now())
    });
    let parent = supervisor.shutdown_handle();
    let driver = {
        let _entered = caller.enter();
        assert!(Instant::now() < historical_at);
        assert_eq!(parent.request_shutdown_since(cutoff), cutoff);
        supervisor.shutdown_report(test_budget())
    };
    let RuntimeSettlement::StoppedWithFailures(stopped) =
        low_level::classify_assuming_owned_callbacks(owner.block_on(driver))
    else {
        panic!("the caller's clock must preserve the native historical interruption");
    };
    assert_eq!(
        stopped.report().latest_prior_callback_interruption_at(),
        Some(historical_at)
    );
}
