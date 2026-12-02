use crate::lifecycle::state::PeriodicRole;
use crate::lifecycle::state::QueueState;
use crate::lifecycle::state::Supervision;

use super::*;

mod subscriber;

use std::{
    future::Future,
    mem::discriminant,
    sync::{Arc, Barrier, atomic::AtomicUsize},
    task::{Context, Wake, Waker},
    thread,
};

const TEST_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(3);

fn driven() -> Shared {
    Shared::new(Supervision::Driven(TEST_ALLOWANCE))
}

fn ready() -> Shared {
    let state = driven();
    state.start_driver();
    assert!(state.mark_ready());
    state
}

#[tokio::test(start_paused = true)]
async fn earlier_native_stop_wakes_each_active_process_phase() {
    for seconds in [1, 2, 3] {
        let state = Arc::new(driven());
        let earlier = Instant::now();
        tokio::time::advance(std::time::Duration::from_secs(5)).await;
        state.request();
        let waiting = state.clone();
        let (entered, entry) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            entered.send(()).unwrap();
            waiting
                .start_driver()
                .elapsed(&waiting, std::time::Duration::from_secs(seconds))
                .await;
        });
        entry.await.unwrap();
        assert!(!task.is_finished());
        state.request_since(earlier);
        tokio::task::yield_now().await;
        assert!(task.is_finished(), "tightened phase did not wake");
        task.await.unwrap();
    }
}

#[tokio::test]
async fn all_startup_orders_require_the_driver_approval_and_acknowledgement() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let state = Arc::new(driven());
        let mut startup = Some(state.register_component());
        for (index, event) in order.into_iter().enumerate() {
            match event {
                0 => drop(state.start_driver()),
                1 => assert!(state.mark_ready()),
                2 => startup.take().unwrap().acknowledge(),
                _ => unreachable!(),
            }
            assert_eq!(
                state.readiness(),
                if index == 2 {
                    Readiness::Ready
                } else {
                    Readiness::Starting
                },
                "startup order {order:?}, step {index}"
            );
        }
        assert!(!state.mark_ready());
    }
}

#[tokio::test]
async fn transition_table_keeps_drain_and_stop_irreversible() {
    use Readiness::{Draining, Ready, Starting, Stopped};
    // Columns: driver start, application approval, drain, force, completion.
    let table = [
        (Starting, [Starting, Starting, Draining, Draining, Stopped]),
        (Ready, [Ready, Ready, Draining, Draining, Stopped]),
        (Draining, [Draining, Draining, Draining, Draining, Stopped]),
        (Stopped, [Stopped; 5]),
    ];
    for (initial, outcomes) in table {
        for (event, expected) in outcomes.into_iter().enumerate() {
            let state = driven();
            match initial {
                Starting => {}
                Ready => {
                    state.start_driver();
                    state.mark_ready();
                }
                Draining => state.request(),
                Stopped => {
                    state.request();
                    state.stop_driver();
                }
            }
            match event {
                0 => drop(state.start_driver()),
                1 => {
                    state.mark_ready();
                }
                2 => state.request(),
                3 => state.force_cancel(),
                4 => state.stop_driver(),
                _ => unreachable!(),
            }
            assert_eq!(state.readiness(), expected, "{initial:?}, event {event}");
        }
    }
}

#[tokio::test]
async fn late_component_acknowledgement_cannot_revive_shutdown() {
    for stopped in [false, true] {
        let state = Arc::new(driven());
        let startup = state.register_component();
        state.mark_ready();
        state.start_driver();
        state.request();
        if stopped {
            state.stop_driver();
        }
        let terminal = state.readiness();
        startup.acknowledge();
        assert_eq!(state.readiness(), terminal);
    }
}

#[tokio::test]
async fn concurrent_request_and_completion_keep_stopped() {
    let state = Arc::new(ready());
    state.request();
    let start = Arc::new(Barrier::new(3));
    let requesting = state.clone();
    let request_start = start.clone();
    let requester = thread::spawn(move || {
        request_start.wait();
        requesting.request();
    });
    let stopping = state.clone();
    let stop_start = start.clone();
    let coordinator = thread::spawn(move || {
        stop_start.wait();
        stopping.stop_driver();
    });
    start.wait();
    requester.join().unwrap();
    coordinator.join().unwrap();
    assert_eq!(state.readiness(), Readiness::Stopped);
}

#[tokio::test]
async fn readiness_reads_remain_available_while_admission_is_held() {
    let state = Arc::new(ready());
    let admission = state.admission();
    let reading = state.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || send.send(reading.readiness()).unwrap());
    let observed = receive.recv_timeout(std::time::Duration::from_secs(2));
    // Release the guard and join even when a regression blocks the reader.
    drop(admission);
    reader.join().unwrap();
    assert_eq!(observed.unwrap(), Readiness::Ready);
}

#[tokio::test]
async fn admission_table_preserves_closure_and_the_active_descendant_exception() {
    use ProcessAdmissionError::{Closed, NotReady, NotRunning};
    // State transitions, then expected root and active-descendant rejections.
    let cases: [(fn(&Shared), _, _); 7] = [
        (|_| {}, Some(NotRunning), Some(NotRunning)),
        (|state| drop(state.start_driver()), Some(NotReady), None),
        (
            |state| {
                state.start_driver();
                state.mark_ready();
            },
            None,
            None,
        ),
        (
            |state| {
                state.start_driver();
                state.request();
            },
            Some(Closed),
            None,
        ),
        (Shared::force_cancel, Some(Closed), Some(Closed)),
        (Shared::fail_task, Some(Closed), Some(Closed)),
        (
            |state| {
                state.force_cancel();
                state.stop_driver();
            },
            Some(Closed),
            Some(Closed),
        ),
    ];
    for (transition, root, descendant) in cases {
        let state = driven();
        transition(&state);
        let active = AtomicBool::new(true);
        let expired = AtomicBool::new(false);
        for (ancestor, expected) in [
            (None, root),
            (Some(&active), descendant),
            (Some(&expired), Some(Closed)),
        ] {
            let admission = state.admission();
            assert_eq!(
                admission
                    .check(ancestor, QueueState::Open)
                    .err()
                    .as_ref()
                    .map(discriminant),
                expected.as_ref().map(discriminant)
            );
            assert!(matches!(
                admission.check(ancestor, QueueState::Closed),
                Err(Closed)
            ));
        }
    }
}

struct LockProbe {
    state: Arc<Shared>,
    wakes: AtomicUsize,
}

impl Wake for LockProbe {
    fn wake(self: Arc<Self>) {
        assert!(
            self.state.admission.try_lock().is_ok(),
            "wake under admission lock"
        );
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn finite_enqueue_wakes_a_driver_outside_the_admission_lock() {
    use crate::lifecycle::{LifecycleCoordinator, ProcessCapacity, ProcessHandle};

    let (coordinator, approval) = LifecycleCoordinator::new(Supervision::Driven(TEST_ALLOWANCE));
    coordinator.shared.start_driver();
    approval.approve();
    let probe = Arc::new(LockProbe {
        state: coordinator.shared.clone(),
        wakes: AtomicUsize::new(0),
    });
    let (handle, mut queue) = ProcessHandle::new(coordinator, ProcessCapacity::new(1).unwrap());
    let waker = Waker::from(probe.clone());
    let mut queued = std::pin::pin!(queue.recv());
    assert!(
        queued
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    let receipt = handle
        .try_spawn("work", |_| async {
            Ok::<_, crate::lifecycle::Fatal<std::io::Error>>(())
        })
        .unwrap();
    assert!(probe.wakes.load(Ordering::SeqCst) > 0);
    let task = queued.await.unwrap();
    task.future.await;
    receipt.wait().await.unwrap();
}

#[tokio::test]
async fn cancellation_and_readiness_wakers_run_outside_the_transition_lock() {
    let state = Arc::new(driven());
    let probes: [Arc<LockProbe>; 3] = std::array::from_fn(|_| {
        Arc::new(LockProbe {
            state: state.clone(),
            wakes: AtomicUsize::new(0),
        })
    });
    let wakers = probes.each_ref().map(|probe| Waker::from(probe.clone()));
    let mut contexts = wakers.each_ref().map(Context::from_waker);
    let mut ready = Box::pin(state.wait_ready());
    let mut drain = Box::pin(state.draining());
    let mut cancel = Box::pin(state.cancelled());
    assert!(ready.as_mut().poll(&mut contexts[0]).is_pending());
    assert!(drain.as_mut().poll(&mut contexts[1]).is_pending());
    assert!(cancel.as_mut().poll(&mut contexts[2]).is_pending());
    state.force_cancel();
    // Every waiter must be notified; redundant wakes are permitted.
    for (index, probe) in probes.iter().enumerate() {
        assert!(probe.wakes.load(Ordering::SeqCst) > 0, "waiter {index}");
    }
    assert!(ready.as_mut().poll(&mut contexts[0]).is_ready());
    assert!(drain.as_mut().poll(&mut contexts[1]).is_ready());
    assert!(cancel.as_mut().poll(&mut contexts[2]).is_ready());
}

#[tokio::test(start_paused = true)]
async fn periodic_admission_separates_support_from_pending_initialization() {
    let graceful = std::time::Duration::from_secs(5);
    let state = ready();
    // Before drain, both classes are admitted and carry no forced clock.
    for support in [false, true] {
        assert_eq!(
            state.admit_periodic(
                if support {
                    PeriodicRole::Support
                } else {
                    PeriodicRole::Ordinary
                },
                graceful
            ),
            PeriodicAdmission::Admitted { forced_at: None },
        );
    }
    state.request();
    let started = state.stop_started().expect("drain records its clock");
    // Ordinary admission closes on drain; initialized support continues and is
    // capped by the already recorded forced-cancellation instant.
    assert_eq!(
        state.admit_periodic(PeriodicRole::Ordinary, graceful),
        PeriodicAdmission::Stopped,
    );
    assert_eq!(
        state.admit_periodic(PeriodicRole::Support, graceful),
        PeriodicAdmission::Admitted {
            forced_at: Some(started + graceful)
        },
    );
    // Forced cancellation closes both.
    state.force_cancel();
    for support in [false, true] {
        assert_eq!(
            state.admit_periodic(
                if support {
                    PeriodicRole::Support
                } else {
                    PeriodicRole::Ordinary
                },
                graceful
            ),
            PeriodicAdmission::Stopped,
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_failure_closes_only_ordinary_periodic_admission() {
    let graceful = std::time::Duration::from_secs(5);
    let state = ready();
    state.fail_task();
    assert_eq!(
        state.admit_periodic(PeriodicRole::Ordinary, graceful),
        PeriodicAdmission::Stopped,
    );
    assert_eq!(
        state.admit_periodic(PeriodicRole::Support, graceful),
        PeriodicAdmission::Admitted { forced_at: None },
    );
}

#[tokio::test(start_paused = true)]
async fn closing_support_rejects_later_support_runs() {
    let graceful = std::time::Duration::from_secs(5);
    let state = ready();
    state.request();
    state.close_support();
    assert!(state.is_support_stopping());
    assert_eq!(
        state.admit_periodic(PeriodicRole::Support, graceful),
        PeriodicAdmission::Stopped,
    );
}

#[tokio::test(start_paused = true)]
#[should_panic(expected = "managed settlement prior interruption recorded before drain started")]
async fn recording_prior_interruption_before_drain_panics() {
    let mut clock = StopClock::default();
    let _ = clock.record_prior_interruption(Instant::now());
}

#[tokio::test(start_paused = true)]
async fn stop_clock_transitions_and_detects_tightened_overlap() {
    let mut clock = StopClock::default();
    assert_eq!(clock.started(), None);

    let t1 = Instant::now();
    tokio::time::advance(std::time::Duration::from_millis(10)).await;
    let t2 = Instant::now();
    tokio::time::advance(std::time::Duration::from_millis(10)).await;
    let t3 = Instant::now();

    assert!(!clock.tighten(ClockSample::Current(t3)));
    assert_eq!(clock.started(), Some(t3));
    assert!(!clock.record_prior_interruption(t2));
    assert!(clock.tighten(ClockSample::Current(t1)));
    assert_eq!(clock.started(), Some(t1));
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

#[test]
fn ordinary_requests_from_another_runtime_use_the_drivers_locked_stop_transition() {
    let caller = paused_runtime();
    let owner = paused_runtime();
    let (state, earlier, at_request) = owner.block_on(async {
        let state = ready();
        let earlier = Instant::now();
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        (state, earlier, Instant::now())
    });
    let _entered = caller.enter();
    assert!(Instant::now() < at_request);
    state.request();
    state.request();
    assert_eq!(state.stop_started(), Some(at_request));
    state.force_cancel();
    assert_eq!(state.cancelled_at(), Some(at_request));
    state.request_since(earlier);
    assert_eq!(state.stop_started(), Some(earlier));
    assert_eq!(state.abort_deadline(), Some(earlier + TEST_ALLOWANCE));
    assert_eq!(state.cancelled_at(), Some(at_request));
}

#[test]
fn owned_start_binds_the_timer_before_the_coordinators_first_poll() {
    use crate::{
        cleanup::CleanupBudget,
        lifecycle::{ShutdownBudget, Supervisor},
    };
    let caller = paused_runtime();
    let owner = paused_runtime();
    for deferred in [false, true] {
        let second = std::time::Duration::from_secs(1);
        let budget = ShutdownBudget::new(
            second,
            second,
            second,
            CleanupBudget::new(second, second, second).unwrap(),
        )
        .unwrap();
        let process = caller.block_on(async { Supervisor::new(budget) });
        let shared = process.coordinator.shared.clone();
        let (running, started) = owner.block_on(async {
            tokio::time::advance(std::time::Duration::from_secs(60)).await;
            let running = if deferred {
                process.start_unapproved().approve_readiness()
            } else {
                process.start()
            };
            assert_eq!(shared.readiness(), Readiness::Starting);
            (running, Instant::now())
        });
        {
            let _entered = caller.enter();
            assert!(Instant::now() < started);
            running.handle().request();
        }
        assert_eq!(shared.stop_started(), Some(started));
        let _report = owner.block_on(running.wait_report());
    }
}

#[test]
fn shutdown_and_readiness_use_the_same_owner_clock_from_either_side_of_the_deadline() {
    for expired in [false, true] {
        let caller = paused_runtime();
        let owner = paused_runtime();
        let (shared, stopped_at) = owner.block_on(async {
            let shared = driven();
            shared.bind_driver_timer();
            shared.set_readiness_deadline(Instant::now() + std::time::Duration::from_secs(5));
            if expired {
                tokio::time::advance(std::time::Duration::from_secs(6)).await;
            }
            (shared, Instant::now())
        });
        caller.block_on(async {
            if !expired {
                tokio::time::advance(std::time::Duration::from_secs(60)).await;
            }
            shared.request();
        });
        assert_eq!(shared.stop_started(), Some(stopped_at));
        assert_eq!(
            shared.startup_progress(),
            if expired {
                ReadinessProgress::DeadlineExceeded
            } else {
                ReadinessProgress::Stopped
            }
        );
    }
}

#[test]
fn a_prelaunch_stop_transfers_elapsed_time_between_independent_clocks() {
    let preparing = paused_runtime();
    let owner = paused_runtime();
    let state = preparing.block_on(async {
        tokio::time::advance(std::time::Duration::from_secs(90)).await;
        let state = Arc::new(driven());
        state.request();
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        state
    });
    owner.block_on(async {
        let expected = Instant::now() - std::time::Duration::from_secs(2);
        let old_deadline = state.abort_deadline().unwrap();
        let waiter = tokio::spawn({
            let state = state.clone();
            async move { state.abort_before(old_deadline).await }
        });
        tokio::task::yield_now().await;
        state.bind_driver_timer();
        tokio::task::yield_now().await;
        assert!(
            waiter.is_finished(),
            "clock transfer must wake deadline observers"
        );
        assert_eq!(waiter.await.unwrap(), expected + TEST_ALLOWANCE);
        assert_eq!(state.stop_started(), Some(expected));
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        state.start_driver();
        assert_eq!(state.stop_started(), Some(expected));
    });
}

#[test]
fn the_first_prelaunch_request_owns_its_clock_until_launch() {
    let construction = paused_runtime();
    let requester = paused_runtime();
    let state = construction.block_on(async { driven() });
    requester.block_on(async {
        let delay = std::time::Duration::from_secs(5);
        tokio::time::advance(delay).await;
        let started = Instant::now();
        state.request();
        tokio::time::advance(delay * 2).await;
        let mut timer = state.start_driver();
        assert_eq!(state.stop_started(), Some(started));
        let mut phase = std::pin::pin!(timer.elapsed(&state, delay));
        assert!(
            phase
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        );
    });
}

#[test]
fn phase_wait_follows_its_owner_after_the_driver_moves() {
    let owner = paused_runtime();
    let caller = paused_runtime();
    let (state, mut timer) = owner.block_on(async {
        let state = driven();
        let timer = state.start_driver();
        state.request();
        (state, timer)
    });
    let delay = std::time::Duration::from_secs(5);
    let mut wait = std::pin::pin!(timer.elapsed(&state, delay));
    let mut context = Context::from_waker(Waker::noop());
    caller.block_on(async {
        tokio::time::advance(delay * 10).await;
        assert!(wait.as_mut().poll(&mut context).is_pending());
    });
    owner.block_on(async { tokio::time::sleep(delay).await });
    caller.block_on(async { assert!(wait.as_mut().poll(&mut context).is_ready()) });
}

#[test]
fn startup_and_service_bind_the_timer_before_initialization() {
    use crate::{
        cleanup::CleanupBudget,
        lifecycle::{ShutdownBudget, Supervisor},
        operation::OperationOwner,
        service,
        startup::Startup,
    };
    use std::{convert::Infallible, time::Duration};

    let caller = paused_runtime();
    let owner = paused_runtime();
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    owner.block_on(async { tokio::time::advance(second * 60).await });
    for path in ["startup", "scoped", "service"] {
        let process = caller.block_on(async { Supervisor::new(budget) });
        let shared = process.coordinator.shared.clone();
        let (owner_handle, started) = owner.block_on(async {
            let context = OperationOwner::new(second * 60).unwrap().into_context();
            let handle: Box<dyn std::any::Any> = match path {
                "startup" => Box::new(
                    Startup::new(process, context, cleanup, |_| {
                        Box::pin(async { Ok::<(), Infallible>(()) })
                    })
                    .start(),
                ),
                "scoped" => Box::new(
                    Startup::scoped(process, context, cleanup, |_| {
                        Box::pin(async { Ok::<(), Infallible>(()) })
                    })
                    .start(),
                ),
                "service" => Box::new(service::start(
                    Startup::scoped(process, context, cleanup, |_| {
                        Box::pin(async { Ok::<(), Infallible>(()) })
                    }),
                    service::NoDiagnostics,
                )),
                _ => unreachable!(),
            };
            (handle, Instant::now())
        });
        let _foreign = caller.enter();
        drop(owner_handle);
        assert_eq!(shared.stop_started(), Some(started), "{path}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_uncertain_stop_cannot_measure_shutdown_duration() {
    let state = ready();
    let captured = Instant::now();
    state
        .lock()
        .request_drain_at(ClockSample::LowerBound(captured), None);
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    state.request_since(captured);
    assert_eq!(state.stop_started(), Some(captured));
    assert_eq!(state.shutdown_duration(), None);
}

#[test]
fn first_poll_requires_a_timer_before_opening_admission() {
    use crate::{
        cleanup::CleanupBudget,
        lifecycle::{ProcessCapacity, ShutdownBudget, Supervisor},
    };
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        time::Duration,
    };
    let second = Duration::from_secs(1);
    let budget = ShutdownBudget::new(
        second,
        second,
        second,
        CleanupBudget::new(second, second, second).unwrap(),
    )
    .unwrap();
    let without_time = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for inside_runtime in [false, true] {
        let _entered = inside_runtime.then(|| without_time.enter());
        let process = Supervisor::with_process_capacity(budget, ProcessCapacity::new(1).unwrap());
        let status = process.status();
        let mut driver = std::pin::pin!(process.run_until(std::future::pending()));
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                driver
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
            }))
            .is_err()
        );
        assert_ne!(status.readiness(), Readiness::Ready);
    }
}

#[tokio::test(start_paused = true)]
async fn abort_deadline_follows_the_stop_clock_and_only_moves_earlier() {
    let allowance = std::time::Duration::from_secs(3);
    // A standalone coordinator has no phases, before or after drain.
    let standalone = Shared::new(Supervision::Standalone);
    standalone.request();
    assert_eq!(standalone.abort_deadline(), None);

    let state = Shared::new(Supervision::Driven(allowance));
    assert_eq!(state.abort_deadline(), None, "no stop time before drain");

    let earlier = Instant::now();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    let requested = Instant::now();
    state.request();
    assert_eq!(state.abort_deadline(), Some(requested + allowance));
    // Forced cancellation and later requests cannot extend the clock.
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    state.force_cancel();
    state.request();
    assert_eq!(state.abort_deadline(), Some(requested + allowance));
    // An earlier native stop time tightens it.
    state.request_since(earlier);
    assert_eq!(state.abort_deadline(), Some(earlier + allowance));
}

#[tokio::test(start_paused = true)]
async fn abort_before_resolves_only_when_the_deadline_moves_earlier() {
    let allowance = std::time::Duration::from_secs(3);
    let state = std::sync::Arc::new(Shared::new(Supervision::Driven(allowance)));
    let earliest = Instant::now();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    let requested = Instant::now();
    let first = requested + allowance;
    // Before drain, and while the deadline stays put, nothing resolves.
    let waiting = tokio::spawn({
        let state = state.clone();
        async move { state.abort_before(first).await }
    });
    tokio::task::yield_now().await;
    state.request();
    state.force_cancel();
    state.request_since(requested + std::time::Duration::from_secs(1));
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "no earlier deadline was published");
    // A deadline already earlier than the caller's resolves at once.
    assert_eq!(state.abort_before(first + allowance).await, first);
    // An earlier stop wakes the waiter with the new deadline.
    state.request_since(earliest);
    assert_eq!(waiting.await.unwrap(), earliest + allowance);
}

/// Forced cancellation records when it began before its token fires, and a
/// later request keeps the first instant.
#[tokio::test(start_paused = true)]
async fn forced_cancellation_records_its_first_instant() {
    let state = ready();
    assert_eq!(state.cancelled_at(), None);
    let forced = Instant::now();
    state.force_cancel();
    assert!(state.is_cancelled());
    assert_eq!(state.cancelled_at(), Some(forced));
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    state.force_cancel();
    assert_eq!(state.cancelled_at(), Some(forced));
}
