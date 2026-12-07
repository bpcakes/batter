use super::{disabled_supervisor, test_budget, wait_for_queued_report};
use crate::{
    EnclosingSupervisorShutdown, RuntimeCallbackFailure, RuntimeSettlement, RuntimeShutdownFailure,
    Supervisor, low_level,
};
use std::time::Duration;
use tokio::time::{Instant, advance};

fn disabled_enclosing_supervisor() -> (Supervisor, EnclosingSupervisorShutdown) {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://postgres:postgres@127.0.0.1:65535/runledger")
        .expect("construct lazy pool");
    Supervisor::builder(&pool, crate::supervisor::tests::test_config())
        .expect("supervisor builder has runtime")
        .disable_worker()
        .disable_scheduler()
        .disable_reaper()
        .prepare()
        .expect("prepare disabled supervisor")
        .start_with_enclosing_clock()
        .expect("start with enclosing clock")
}

#[tokio::test(start_paused = true)]
async fn untimed_native_stop_acknowledges_the_first_known_stop() {
    let (supervisor, enclosing) = disabled_enclosing_supervisor();
    let stop = &supervisor.shutdown;
    let captured = Instant::now();
    advance(Duration::from_secs(2)).await;
    let forwarded = Instant::now();
    advance(Duration::from_secs(1)).await;

    let cause = crate::RuntimeShutdownCause::LoopFailure("worker");
    stop.request_with_sample(cause.clone(), || None);
    assert!(enclosing.is_shutdown_requested());
    stop.request();
    assert_eq!(stop.requested_at(), None);
    assert_eq!(
        low_level::request_shutdown_since(&enclosing, forwarded),
        forwarded
    );
    assert_eq!(
        low_level::request_shutdown_since(&enclosing, Instant::now()),
        forwarded
    );
    assert_eq!(stop.enclosing_clock().started_at(), Some(forwarded));
    assert_eq!(stop.allowance_started_at(), Some(captured));
    assert_eq!(stop.cause(), cause);
}

#[tokio::test(start_paused = true)]
async fn classification_uses_the_enclosing_clock_even_after_report_delivery() {
    for assuming_owned in [true, false] {
        let (supervisor, parent) = disabled_enclosing_supervisor();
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
        low_level::request_shutdown_since(&parent, later);
        let driver = supervisor.shutdown_report(test_budget());
        wait_for_queued_report(&driver).await;
        // Exercise both the queued report and the report already held by its consumer.
        if assuming_owned {
            low_level::request_shutdown_since(&parent, enclosing);
        }
        let report = driver.await;
        if !assuming_owned {
            low_level::request_shutdown_since(&parent, enclosing);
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
    let (supervisor, parent) = disabled_enclosing_supervisor();
    let boundary = Instant::now();
    supervisor
        .descendants
        .record_callback(RuntimeCallbackFailure::TimedOut {
            callback: "handler",
        });
    advance(Duration::from_secs(1)).await;
    let driver = supervisor.shutdown_report(test_budget());
    wait_for_queued_report(&driver).await;
    low_level::request_shutdown_since(&parent, boundary);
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
    let (supervisor, parent, cutoff) = owner.block_on(async {
        let (supervisor, parent) = disabled_enclosing_supervisor();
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
        (supervisor, parent, cutoff)
    });
    let driver = {
        let _entered = caller.enter();
        assert!(Instant::now() < cutoff);
        supervisor.shutdown_report(test_budget()) // harvests the second join on the caller
    };
    let settlement = owner.block_on(async {
        low_level::request_shutdown_since(&parent, cutoff);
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
    let (supervisor, parent, historical_at, cutoff) = owner.block_on(async {
        let (supervisor, parent) = disabled_enclosing_supervisor();
        advance(Duration::from_secs(5)).await;
        let historical_at = Instant::now();
        supervisor
            .descendants
            .record_callback(RuntimeCallbackFailure::TimedOut {
                callback: "handler",
            });
        advance(Duration::from_secs(1)).await;
        (supervisor, parent, historical_at, Instant::now())
    });
    let driver = {
        let _entered = caller.enter();
        assert!(Instant::now() < historical_at);
        assert_eq!(low_level::request_shutdown_since(&parent, cutoff), cutoff);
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

// Run through the bounded child-process harness: a panic during TLS Drop aborts
// the process before the test harness can report it as an ordinary failure.
pub(super) fn drop_waiter_after_tokio_thread_local_teardown() {
    use crate::RuntimeShutdownDriver;
    use std::cell::RefCell;
    thread_local! {
        static WAITER: RefCell<Option<RuntimeShutdownDriver>> = const { RefCell::new(None) };
    }
    let owner = paused_runtime();
    let (driver, signal, expected, destruction) = owner.block_on(async {
        let supervisor = disabled_supervisor();
        let signal = supervisor.shutdown.clone();
        advance(Duration::from_secs(60)).await;
        let (entered, entry) = tokio::sync::oneshot::channel();
        let (dropped, destruction) = tokio::sync::oneshot::channel();
        let driver = supervisor.run_until_shutdown_report(
            crate::RuntimeShutdownSignal::infallible(super::PendingDropSignal {
                entered: Some(entered),
                dropped: Some(dropped),
            }),
            test_budget(),
        );
        entry
            .await
            .expect("signal owner is active before the waiter moves");
        (driver, signal, Instant::now(), destruction)
    });
    std::thread::spawn(move || {
        WAITER.with(|waiter| *waiter.borrow_mut() = Some(driver));
        // Force registration after WAITER, so Tokio's TLS is destroyed first.
        assert!(
            tokio::runtime::Handle::try_current()
                .expect_err("new thread has no active runtime")
                .is_missing_context()
        );
    })
    .join()
    .expect("waiter destruction returns");
    assert_eq!(signal.requested_at(), Some(expected));
    owner
        .block_on(destruction)
        .expect("native settlement destroys the pending signal");
}

#[test]
fn a_closed_callers_spawn_drops_the_waiter_and_requests_native_stop() {
    let caller = paused_runtime();
    let closed = caller.handle().clone();
    drop(caller);
    let owner = paused_runtime();
    let (driver, signal, expected) = owner.block_on(async {
        let supervisor = disabled_supervisor();
        let signal = supervisor.shutdown.clone();
        advance(Duration::from_secs(30)).await;
        let driver = supervisor
            .run_until_shutdown_report(crate::RuntimeShutdownSignal::pending(), test_budget());
        (driver, signal, Instant::now())
    });
    let rejected = {
        let _entered = closed.enter();
        tokio::spawn(driver)
    };
    assert!(
        owner
            .block_on(rejected)
            .expect_err("runtime rejected the waiter")
            .is_cancelled()
    );
    assert_eq!(signal.requested_at(), Some(expected));
}
