use super::*;
use crate::{
    cleanup::CleanupBudget,
    lifecycle::{ShutdownBudget, Supervisor},
};
use std::time::Duration;

#[test]
fn a_prelaunch_stop_wakes_deadline_observers_for_either_clock_offset() {
    for (preparing_advance, owner_advance) in [
        (Duration::from_secs(90), Duration::ZERO),
        (Duration::ZERO, Duration::from_secs(90)),
    ] {
        let preparing = paused_runtime();
        let owner = paused_runtime();
        let state = preparing.block_on(async {
            if !preparing_advance.is_zero() {
                tokio::time::advance(preparing_advance).await;
            }
            let state = Arc::new(driven());
            state.request();
            tokio::time::advance(Duration::from_secs(2)).await;
            state
        });
        owner.block_on(async {
            if !owner_advance.is_zero() {
                tokio::time::advance(owner_advance).await;
            }
            let expected = Instant::now() - Duration::from_secs(2);
            let old_deadline = state.abort_deadline().unwrap();
            assert!(!old_deadline.was_rebound());
            let waiter = tokio::spawn({
                let state = state.clone();
                async move { state.abort_deadline_changed(old_deadline).await }
            });
            tokio::task::yield_now().await;
            state.bind_driver_timer();
            tokio::task::yield_now().await;
            assert!(
                waiter.is_finished(),
                "clock transfer must wake deadline observers (preparing={preparing_advance:?}, owner={owner_advance:?})"
            );
            let rebound = waiter.await.unwrap();
            assert!(rebound.was_rebound());
            assert_eq!(rebound.instant(), expected + TEST_ALLOWANCE);
            assert_eq!(state.stop_started(), Some(expected));

            // Subsequent waits on the rebound observation stay pending until the
            // stop clock genuinely tightens on the owner's domain.
            let next = tokio::spawn({
                let state = state.clone();
                async move { state.abort_deadline_changed(rebound).await }
            });
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_secs(1)).await;
            state.start_driver();
            tokio::task::yield_now().await;
            assert!(
                !next.is_finished(),
                "post-rebind launch on the same clock must not spuriously wake waiters"
            );
            assert_eq!(state.stop_started(), Some(expected));

            let tightened = expected - Duration::from_secs(1);
            state.request_since(tightened);
            let moved = next.await.unwrap();
            assert!(moved.was_rebound());
            assert_eq!(moved.instant(), tightened + TEST_ALLOWANCE);
        });
    }
}

#[test]
fn waiting_after_a_clock_rebind_resolves_immediately_without_comparing_clocks() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let state = preparing.block_on(async {
        let state = Arc::new(driven());
        state.request();
        tokio::time::advance(Duration::from_secs(2)).await;
        state
    });
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        let old_deadline = state.abort_deadline().unwrap();
        let expected = Instant::now() - Duration::from_secs(2);
        // Rebind occurs between reading the prelaunch deadline and awaiting changes.
        state.bind_driver_timer();
        let mut changed = std::pin::pin!(state.abort_deadline_changed(old_deadline));
        let ready = changed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        assert_eq!(
            ready,
            std::task::Poll::Ready(AbortDeadline::new(
                expected + TEST_ALLOWANCE,
                DeadlineEpoch::Rebound,
            ))
        );
    });
}

#[test]
fn same_clock_launch_does_not_rebind_or_spuriously_wake_deadline_waiters() {
    let owner = paused_runtime();
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(30)).await;
        let state = Arc::new(driven());
        state.request();
        let initial = state.abort_deadline().unwrap();
        assert!(!initial.was_rebound());
        let waiter = tokio::spawn({
            let state = state.clone();
            async move { state.abort_deadline_changed(initial).await }
        });
        tokio::task::yield_now().await;
        state.bind_driver_timer();
        state.start_driver();
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "same-clock launch must not invalidate the deadline"
        );
        assert_eq!(state.abort_deadline(), Some(initial));
        waiter.abort();
    });
}

#[test]
fn lost_prelaunch_budget_wakes_waiters_even_when_owner_clock_is_ahead() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let state = preparing.block_on(async {
        let state = Arc::new(driven());
        state.request();
        state
    });
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        let old_deadline = state.abort_deadline().unwrap();
        let now = Instant::now();
        assert!(now > old_deadline.instant());
        let waiter = tokio::spawn({
            let state = state.clone();
            async move { state.abort_deadline_changed(old_deadline).await }
        });
        tokio::task::yield_now().await;
        {
            let mut guard = state.lock();
            guard.stop_clock = StopClock::Draining(StopWindow::PrelaunchBudgetLost(now));
        }
        state.changed.notify_waiters();
        tokio::task::yield_now().await;
        assert!(
            waiter.is_finished(),
            "lost prelaunch budget must wake waiters regardless of numeric instant offset"
        );
        let rebound = waiter.await.unwrap();
        assert!(rebound.was_rebound());
        assert_eq!(rebound.instant(), now);
    });
}

#[test]
fn public_signal_wakes_on_cross_clock_supervisor_start_when_owner_is_ahead() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let second = Duration::from_secs(1);
    let budget = ShutdownBudget::new(
        second,
        Duration::from_secs(2),
        second,
        CleanupBudget::new(second, second, second).unwrap(),
    )
    .unwrap();
    let (supervisor, signal, old_deadline) = preparing.block_on(async {
        let supervisor = Supervisor::new(budget);
        let handle = supervisor.handle();
        let signal = handle.signal();
        handle.request();
        let old_deadline = signal.abort_deadline().expect("prelaunch drain recorded");
        tokio::time::advance(second).await;
        (supervisor, signal, old_deadline)
    });
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        let expected = Instant::now() - second + Duration::from_secs(3);
        assert!(expected > old_deadline.instant());
        let waiter = tokio::spawn(async move { signal.abort_deadline_changed(old_deadline).await });
        tokio::task::yield_now().await;
        let running = supervisor.start();
        let rebound = waiter.await.unwrap();
        assert!(rebound.was_rebound());
        assert_eq!(rebound.instant(), expected);
        let _report = running.wait_report().await;
    });
}
