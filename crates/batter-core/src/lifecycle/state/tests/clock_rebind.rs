use super::*;
use crate::{
    cleanup::CleanupBudget,
    lifecycle::{ShutdownBudget, Supervisor},
};
use std::{task::Poll, time::Duration};

struct WakeCounter(AtomicUsize);

impl WakeCounter {
    fn new() -> Arc<Self> {
        Arc::new(Self(AtomicUsize::new(0)))
    }

    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_prelaunch_stop_wakes_registered_deadline_observers_for_either_clock_offset() {
    for (preparing_advance, owner_advance) in [
        (Duration::from_secs(90), Duration::ZERO),
        (Duration::ZERO, Duration::from_secs(90)),
    ] {
        let preparing = paused_runtime();
        let owner = paused_runtime();
        let (state, old_deadline) = preparing.block_on(async {
            if !preparing_advance.is_zero() {
                tokio::time::advance(preparing_advance).await;
            }
            let state = Arc::new(driven());
            state.request();
            let old = state.abort_deadline().unwrap();
            assert!(old.instant_on_current_clock().is_some());
            assert!(!old.was_rebound());
            tokio::time::advance(Duration::from_secs(2)).await;
            (state, old)
        });
        let rebound = owner.block_on(async {
            if !owner_advance.is_zero() {
                tokio::time::advance(owner_advance).await;
            }
            let expected = Instant::now() - Duration::from_secs(2);
            // The prelaunch observation belongs to `preparing`'s clock, not `owner`'s.
            assert_eq!(old_deadline.instant_on_current_clock(), None);
            assert_eq!(old_deadline.remaining(), Some(Duration::from_secs(1)));

            let wakes = WakeCounter::new();
            let waker = Waker::from(wakes.clone());
            let mut cx = Context::from_waker(&waker);
            let mut waiter = std::pin::pin!(old_deadline.changed());
            assert!(
                waiter.as_mut().poll(&mut cx).is_pending(),
                "waiter must register on changed notify before rebinding"
            );
            assert_eq!(wakes.count(), 0);

            state.bind_driver_timer();
            assert!(
                wakes.count() > 0,
                "clock transfer must wake already-pending deadline observers (preparing={preparing_advance:?}, owner={owner_advance:?})"
            );
            let Poll::Ready(rebound) = waiter.as_mut().poll(&mut cx) else {
                panic!("woken waiter must resolve with the rebound deadline");
            };
            assert!(rebound.was_rebound());
            assert_eq!(
                rebound.instant_on_current_clock(),
                Some(expected + TEST_ALLOWANCE)
            );
            assert_eq!(rebound.remaining(), Some(Duration::from_secs(1)));
            assert_eq!(state.stop_started(), Some(expected));

            // Subsequent waits on the rebound observation stay pending across
            // same-clock start_driver() until the clock genuinely tightens.
            {
                wakes.reset();
                let mut next = std::pin::pin!(rebound.changed());
                assert!(next.as_mut().poll(&mut cx).is_pending());
                tokio::time::advance(Duration::from_secs(1)).await;
                state.start_driver();
                assert!(
                    next.as_mut().poll(&mut cx).is_pending(),
                    "post-rebind launch on the same clock must not resolve deadline waiters"
                );
                assert_eq!(state.stop_started(), Some(expected));

                wakes.reset();
                let tightened = expected - Duration::from_secs(1);
                state.request_since(tightened);
                assert!(wakes.count() > 0);
                let Poll::Ready(moved) = next.as_mut().poll(&mut cx) else {
                    panic!("tightening on owner clock must resolve waiter");
                };
                assert!(moved.was_rebound());
                assert_eq!(
                    moved.instant_on_current_clock(),
                    Some(tightened + TEST_ALLOWANCE)
                );
            }
            rebound
        });
        // On `preparing`, the rebound observation refuses to expose `owner`'s raw
        // instant while still reporting owner-clock remaining duration accurately.
        preparing.block_on(async {
            assert_eq!(rebound.instant_on_current_clock(), None);
            assert_eq!(rebound.remaining(), Some(Duration::ZERO));
        });
    }
}

#[test]
fn waiting_after_a_clock_rebind_resolves_immediately_without_comparing_clocks() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let (state, old_deadline) = preparing.block_on(async {
        let state = Arc::new(driven());
        state.request();
        let old = state.abort_deadline().unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        (state, old)
    });
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        let expected = Instant::now() - Duration::from_secs(2);
        // Rebind occurs between reading the prelaunch deadline and awaiting changes.
        state.bind_driver_timer();
        let mut changed = std::pin::pin!(old_deadline.changed());
        let Poll::Ready(rebound) = changed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("waiter created after rebind must resolve on first poll");
        };
        assert!(rebound.was_rebound());
        assert_eq!(
            rebound.instant_on_current_clock(),
            Some(expected + TEST_ALLOWANCE)
        );
    });
}

#[test]
fn same_clock_launch_does_not_rebind_or_wake_deadline_waiters() {
    let owner = paused_runtime();
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(30)).await;
        let state = Arc::new(driven());
        state.request();
        let initial = state.abort_deadline().unwrap();
        assert!(!initial.was_rebound());
        let wakes = WakeCounter::new();
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        {
            let mut waiter = std::pin::pin!(initial.changed());
            assert!(waiter.as_mut().poll(&mut cx).is_pending());

            state.bind_driver_timer();
            assert_eq!(wakes.count(), 0, "same-clock bind must not wake waiters");
            state.start_driver();
            assert!(
                waiter.as_mut().poll(&mut cx).is_pending(),
                "same-clock launch must not invalidate the deadline"
            );
        }
        assert_eq!(state.abort_deadline(), Some(initial));
    });
}

#[test]
fn lost_prelaunch_budget_wakes_registered_waiters_when_owner_clock_is_ahead() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let (state, old_deadline) = preparing.block_on(async {
        let state = Arc::new(driven());
        state.request();
        let old = state.abort_deadline().unwrap();
        (state, old)
    });
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        let now = Instant::now();
        assert!(now > old_deadline.raw_instant());
        let wakes = WakeCounter::new();
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiter = std::pin::pin!(old_deadline.changed());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        {
            let mut guard = state.lock();
            guard.driver = DriverState::Owned(DriverClock::capture());
            guard.stop_clock = StopClock::Draining(StopWindow::PrelaunchBudgetLost(now));
        }
        state.changed.notify_waiters();
        assert!(
            wakes.count() > 0,
            "lost prelaunch budget must wake pending waiters"
        );
        let Poll::Ready(rebound) = waiter.as_mut().poll(&mut cx) else {
            panic!("lost prelaunch budget must resolve regardless of numeric instant offset");
        };
        assert!(rebound.was_rebound());
        assert_eq!(rebound.instant_on_current_clock(), Some(now));
        assert_eq!(rebound.remaining(), Some(Duration::ZERO));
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
    let (supervisor, old_deadline) = preparing.block_on(async {
        let supervisor = Supervisor::new(budget);
        let handle = supervisor.handle();
        let signal = handle.signal();
        handle.request();
        let old_deadline = signal.abort_deadline().expect("prelaunch drain recorded");
        tokio::time::advance(second).await;
        (supervisor, old_deadline)
    });
    owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        let expected = Instant::now() - second + Duration::from_secs(3);
        assert!(expected > old_deadline.raw_instant());
        assert_eq!(old_deadline.instant_on_current_clock(), None);

        let wakes = WakeCounter::new();
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiter = std::pin::pin!(old_deadline.changed());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());

        let running = supervisor.start();
        assert!(wakes.count() > 0);
        let Poll::Ready(rebound) = waiter.as_mut().poll(&mut cx) else {
            panic!("supervisor launch on a distinct clock must resolve pending deadline waiter");
        };
        assert!(rebound.was_rebound());
        assert_eq!(rebound.instant_on_current_clock(), Some(expected));
        assert_eq!(rebound.remaining(), Some(Duration::from_secs(2)));
        let _report = running.wait_report().await;
    });
}

#[tokio::test(start_paused = true)]
async fn deadline_observations_are_isolated_per_supervisor() {
    let first = Arc::new(driven());
    let second = Arc::new(driven());
    let earlier = Instant::now();
    tokio::time::advance(Duration::from_secs(5)).await;
    first.request();
    second.request();
    let deadline_a = first.abort_deadline().unwrap();
    let deadline_b = second.abort_deadline().unwrap();
    assert_eq!(
        deadline_a.instant_on_current_clock(),
        deadline_b.instant_on_current_clock()
    );
    assert_ne!(
        deadline_a, deadline_b,
        "observations from distinct supervisors must not compare equal"
    );

    let wakes = WakeCounter::new();
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    let mut wait_a = std::pin::pin!(deadline_a.changed());
    assert!(wait_a.as_mut().poll(&mut cx).is_pending());

    second.request_since(earlier);
    assert_eq!(wakes.count(), 0);
    assert!(wait_a.as_mut().poll(&mut cx).is_pending());

    first.request_since(earlier);
    assert!(wakes.count() > 0);
    assert!(wait_a.as_mut().poll(&mut cx).is_ready());
}

#[tokio::test(start_paused = true)]
async fn uncertain_forced_cancellation_closes_admission_without_publishing_a_lower_bound() {
    let launched = Instant::now();
    let state = Arc::new(ready());
    tokio::time::advance(Duration::from_secs(60)).await;
    state.request();
    {
        let mut guard = state.lock();
        guard.stop_clock.force(ClockSample::LowerBound(launched));
    }
    assert!(state.is_forced_cancelled());
    assert_eq!(
        state.cancelled_at(),
        None,
        "an uncertain lower bound must not be reported as an exact forced cancellation instant"
    );
    assert_eq!(state.cancelled_at_on_current_clock(), None);
    assert_eq!(
        state.admit_periodic(PeriodicRole::Support, Duration::from_secs(5)),
        PeriodicAdmission::Stopped
    );
    let active = AtomicBool::new(true);
    assert!(matches!(
        state.admission().check(Some(&active), QueueState::Open),
        Err(ProcessAdmissionError::Closed)
    ));
}

#[test]
fn superseded_prelaunch_deadline_rejects_projections_after_owner_clock_advances() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let (state, old_deadline) = preparing.block_on(async {
        let state = Arc::new(driven());
        state.request();
        let old = state.abort_deadline().unwrap();
        assert!(old.instant_on_current_clock().is_some());
        assert_eq!(old.remaining(), Some(TEST_ALLOWANCE));
        (state, old)
    });
    let rebound = owner.block_on(async {
        tokio::time::advance(Duration::from_secs(90)).await;
        state.bind_driver_timer();
        // Advance the owning runtime past the entire abort allowance while
        // `preparing` stays frozen at its prelaunch instant.
        tokio::time::advance(TEST_ALLOWANCE + Duration::from_secs(10)).await;
        let rebound = state.abort_deadline().unwrap();
        assert!(rebound.was_rebound());
        assert_eq!(rebound.remaining(), Some(Duration::ZERO));
        assert_eq!(
            old_deadline.remaining(),
            None,
            "superseded prelaunch observation must not project from preparing's frozen clock on owner"
        );
        assert_eq!(old_deadline.instant_on_current_clock(), None);
        rebound
    });
    // Back on the frozen `preparing` runtime, the old witness must reject both
    // projections instead of reporting positive remaining time or a stale instant.
    preparing.block_on(async {
        assert_eq!(
            old_deadline.remaining(),
            None,
            "superseded prelaunch observation must not report stale positive remaining time on frozen preparing clock"
        );
        assert_eq!(
            old_deadline.instant_on_current_clock(),
            None,
            "superseded prelaunch observation must not expose stale instant on preparing clock"
        );
        // Refreshing via `changed()` yields the rebound observation, whose
        // `remaining()` reflects the expired owner clock.
        let mut waiter = std::pin::pin!(old_deadline.changed());
        let Poll::Ready(refreshed) = waiter
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("superseded prelaunch witness must still resolve changed() immediately");
        };
        assert_eq!(refreshed, rebound);
        assert_eq!(refreshed.remaining(), Some(Duration::ZERO));
        assert_eq!(refreshed.instant_on_current_clock(), None);
    });
}
