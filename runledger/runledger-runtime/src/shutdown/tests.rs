use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Barrier, watch};

use super::*;

#[tokio::test]
async fn missing_sample_preserves_pre_request_order() {
    let mut state = ShutdownState::default();
    assert!(matches!(
        state.interruption_time(|| None),
        InterruptionTime::BeforeStop { sampled_at: None }
    ));
    state.record_request(ShutdownRequest::native(
        None,
        tokio::time::Instant::now(),
        crate::RuntimeShutdownCause::Requested,
    ));
    assert!(matches!(
        state.interruption_time(|| panic!("an existing stop needs no sample")),
        InterruptionTime::DuringStop
    ));
}

#[tokio::test(start_paused = true)]
async fn failed_sample_uses_capture_only_for_the_local_allowance() {
    use crate::settlement::{RuntimeShutdownObservations, TaskRegistry};
    use crate::{
        RuntimeCallbackFailure, RuntimeSettlement, RuntimeShutdownReport, RuntimeShutdownSettlement,
    };
    use futures_util::FutureExt;
    use tokio::time::{Instant, advance};

    let (stop, _) = ShutdownSignal::channel();
    let registry = TaskRegistry::supervised(stop.clone());
    let captured = Instant::now();
    advance(Duration::from_secs(2)).await;
    let callback = Instant::now();
    registry.record_callback(RuntimeCallbackFailure::TimedOut {
        callback: "handler",
    });
    advance(Duration::from_secs(2)).await;
    let forwarded = Instant::now();

    assert_eq!(
        stop.request_enclosing_with_sample(forwarded, || None),
        forwarded
    );
    assert_eq!(stop.enclosing_clock().started_at(), Some(forwarded));
    assert_eq!(stop.allowance_started_at(), Some(captured));
    assert!(
        stop.phase_elapsed(Duration::from_secs(3))
            .now_or_never()
            .is_some()
    );
    // A later successful forward must acknowledge the original stop again.
    advance(Duration::from_secs(1)).await;
    assert_eq!(stop.handle().request_since(Instant::now()), forwarded);
    let (observations, pending) = registry.settlement_snapshot();
    assert!(pending.is_empty());
    let report = RuntimeShutdownReport::from_observations(
        stop.cause(),
        Vec::new(),
        observations,
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    );
    let RuntimeSettlement::StoppedWithFailures(stopped) =
        crate::low_level::classify_assuming_owned_callbacks(report)
    else {
        panic!("a strictly historical callback allows owned-callback cleanup")
    };
    assert_eq!(
        stopped.report().latest_prior_callback_interruption_at(),
        Some(callback)
    );
}

fn test_task_id() -> tokio::task::Id {
    let handle = tokio::spawn(async {});
    let id = handle.id();
    handle.abort();
    id
}

#[tokio::test]
async fn signal_error_trigger_commits_one_legal_winning_state() {
    let (signal, _) = ShutdownSignal::channel();
    let task_state = crate::shutdown_signal::ShutdownSignalTaskState::pending_for_tests();

    signal.request_after_signal_trigger(
        &task_state,
        crate::shutdown_signal::SignalTrigger::Output(Some(
            crate::RuntimeShutdownSignalError::new(io::Error::other("signal failed")),
        )),
    );

    assert_eq!(signal.cause(), crate::RuntimeShutdownCause::SignalFailed);
    assert!(signal.signal_error().is_some());
    assert!(task_state.is_initiating());
}

#[tokio::test]
async fn signal_error_trigger_commits_one_legal_losing_state() {
    let (signal, _) = ShutdownSignal::channel();
    let task_state = crate::shutdown_signal::ShutdownSignalTaskState::pending_for_tests();
    signal.request_with(crate::RuntimeShutdownCause::LoopFailure("first"));

    signal.request_after_signal_trigger(
        &task_state,
        crate::shutdown_signal::SignalTrigger::Output(Some(
            crate::RuntimeShutdownSignalError::new(io::Error::other("later signal failure")),
        )),
    );

    assert_eq!(
        signal.cause(),
        crate::RuntimeShutdownCause::LoopFailure("first")
    );
    assert!(signal.signal_error().is_some());
    assert!(!task_state.is_initiating());
}

#[tokio::test(start_paused = true)]
async fn tightening_wakes_a_phase_that_is_already_awaiting_its_old_timer() {
    let (signal, _) = ShutdownSignal::channel();
    let earlier = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(5)).await;
    signal.request();
    let waiting = signal.clone();
    let (entered, entry) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        entered.send(()).expect("waiter entry observed");
        waiting.phase_elapsed(Duration::from_secs(3)).await;
    });
    entry.await.expect("waiter has polled");
    assert!(!task.is_finished());
    signal.handle().request_since(earlier);
    tokio::task::yield_now().await;
    assert!(task.is_finished(), "tightened native timer did not wake");
    task.await.expect("native phase waiter joined");
}

#[tokio::test(start_paused = true)]
async fn earlier_parent_tightens_active_phase_wait_without_replacing_native_cause() {
    use futures_util::FutureExt;
    let (signal, _) = ShutdownSignal::channel();
    let parent_started = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(5)).await;
    signal.request_with(crate::RuntimeShutdownCause::LoopFailure("first"));
    let phase = signal.phase_elapsed(Duration::from_secs(12));
    tokio::pin!(phase);
    assert!(phase.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(8)).await;
    assert!(phase.as_mut().now_or_never().is_none());
    signal.handle().request_since(parent_started);
    assert!(phase.as_mut().now_or_never().is_some());
    assert_eq!(signal.requested_at(), Some(parent_started));
    assert_eq!(
        signal.cause(),
        crate::RuntimeShutdownCause::LoopFailure("first")
    );
}

#[tokio::test(start_paused = true)]
async fn later_requests_do_not_extend_an_active_phase_wait() {
    use futures_util::FutureExt;
    let (signal, _) = ShutdownSignal::channel();
    let first = tokio::time::Instant::now();
    signal.request();
    let phase = signal.phase_elapsed(Duration::from_secs(2));
    tokio::pin!(phase);
    assert!(phase.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    signal.request_with(crate::RuntimeShutdownCause::DescendantFailure {
        task: "later",
        id: test_task_id(),
    });
    assert!(phase.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(phase.as_mut().now_or_never().is_some());
    assert_eq!(signal.requested_at(), Some(first));
    assert_eq!(signal.cause(), crate::RuntimeShutdownCause::Requested);
}

#[tokio::test(start_paused = true)]
async fn enclosing_stop_clock_is_retained_without_restarting_native_allowance() {
    let (signal, _) = ShutdownSignal::channel();
    let started = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(3)).await;
    signal.handle().request_since(started);
    assert_eq!(signal.requested_at(), Some(started));
    signal.handle().request();
    signal.handle().requested().await;
    assert_eq!(signal.requested_at(), Some(started));
}

#[tokio::test(start_paused = true)]
async fn duplicate_enclosing_stop_with_failed_sample_preserves_grace_allowance() {
    let (signal, _) = ShutdownSignal::channel();
    tokio::time::advance(Duration::from_secs(100)).await;
    let stop_at = tokio::time::Instant::now();
    signal.request();
    assert_eq!(signal.allowance_started_at(), Some(stop_at));

    let acknowledged = signal.request_enclosing_with_sample(stop_at, || None);
    assert_eq!(acknowledged, stop_at);
    assert_eq!(signal.allowance_started_at(), Some(stop_at));
}

#[tokio::test(start_paused = true)]
async fn future_parent_clock_cannot_delay_shutdown_and_native_cause_stays_first() {
    let (signal, _) = ShutdownSignal::channel();
    let now = tokio::time::Instant::now();
    signal.handle().request_since(now + Duration::from_secs(30));
    assert_eq!(signal.requested_at(), Some(now));
    let (native, _) = ShutdownSignal::channel();
    let descendant = crate::RuntimeShutdownCause::DescendantFailure {
        task: "native",
        id: test_task_id(),
    };
    native.request_with(descendant.clone());
    native.handle().request_since(now);
    assert_eq!(native.cause(), descendant);
}

#[tokio::test(start_paused = true)]
async fn cancelled_stop_observer_never_requests_native_shutdown() {
    let (signal, _) = ShutdownSignal::channel();
    let handle = signal.handle();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), handle.requested())
            .await
            .is_err()
    );
    assert!(!handle.is_requested());
    handle.request();
    handle.requested().await;
}

#[tokio::test]
async fn repeated_requests_keep_watch_state_observable() {
    let (shutdown, mut receiver) = ShutdownSignal::channel();

    shutdown.request();

    assert!(shutdown.is_requested());
    assert!(receiver.has_changed().expect("receiver should see request"));
    assert!(*receiver.borrow_and_update());

    shutdown.request();

    assert!(shutdown.is_requested());
    assert!(
        receiver
            .has_changed()
            .expect("receiver should see repeated request")
    );
    assert!(*receiver.borrow_and_update());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_requests_converge_on_watch_state() {
    const REQUESTERS: usize = 8;

    let (shutdown, mut receiver) = ShutdownSignal::channel();
    let barrier = Arc::new(Barrier::new(REQUESTERS + 1));
    let mut requesters = Vec::with_capacity(REQUESTERS);

    for _ in 0..REQUESTERS {
        let handle = shutdown.handle();
        let barrier = Arc::clone(&barrier);
        requesters.push(tokio::spawn(async move {
            barrier.wait().await;
            handle.request();
        }));
    }

    barrier.wait().await;
    for requester in requesters {
        requester.await.expect("shutdown requester must not panic");
    }

    assert!(shutdown.is_requested());
    assert!(receiver.has_changed().expect("receiver should see request"));
    assert!(*receiver.borrow_and_update());
}

#[tokio::test]
async fn request_is_retained_after_all_receivers_are_dropped() {
    let (shutdown, receiver) = ShutdownSignal::channel();
    drop(receiver);

    shutdown.request();

    assert!(shutdown.is_requested());
    let replacement_receiver = shutdown.shutdown_tx.subscribe();
    assert!(*replacement_receiver.borrow());
}

#[tokio::test]
async fn sender_and_receiver_clones_keep_channel_open_until_the_last_drop() {
    let (shutdown, receiver) = ShutdownSignal::channel();
    let handle = shutdown.handle();
    let surviving_receiver = receiver.clone();

    drop(shutdown);
    drop(receiver);

    assert!(!is_requested_or_closed(&surviving_receiver));

    handle.request();

    assert!(handle.is_requested());
    assert!(is_requested_or_closed(&surviving_receiver));
}

#[test]
fn requested_or_closed_detects_request_before_sender_close() {
    let (shutdown_tx, shutdown_rx) = watch::channel(true);
    drop(shutdown_tx);

    assert!(is_requested_or_closed(&shutdown_rx));
}

#[test]
fn requested_or_closed_detects_sender_close_before_request() {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    drop(shutdown_tx);

    assert!(is_requested_or_closed(&shutdown_rx));
}

#[tokio::test]
async fn wait_for_request_or_timeout_returns_false_on_timeout_or_false_update() {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    assert!(
        !wait_for_request_or_timeout(&mut shutdown_rx, Duration::from_millis(1)).await,
        "poll timeout should not be reported as shutdown"
    );

    shutdown_tx
        .send(false)
        .expect("receiver should remain active");
    assert!(
        !wait_for_request_or_timeout(&mut shutdown_rx, Duration::from_secs(1)).await,
        "non-shutdown watch updates should only wake the waiter"
    );
}

#[tokio::test]
async fn wait_for_request_or_timeout_returns_true_on_request_or_closed_sender() {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    shutdown_tx
        .send(true)
        .expect("receiver should remain active");
    assert!(wait_for_request_or_timeout(&mut shutdown_rx, Duration::from_secs(1)).await);

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    drop(shutdown_tx);
    assert!(wait_for_request_or_timeout(&mut shutdown_rx, Duration::from_secs(1)).await);
}

#[tokio::test]
async fn wait_for_request_ignores_false_updates() {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let waiter = tokio::spawn(async move {
        wait_for_request(&mut shutdown_rx).await;
    });

    shutdown_tx
        .send(false)
        .expect("receiver should remain active");
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());

    shutdown_tx
        .send(true)
        .expect("receiver should remain active");
    waiter.await.expect("request waiter must not panic");
}
