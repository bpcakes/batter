use super::*;
use crate::{
    RuntimeSettlement, RuntimeShutdownCause, RuntimeShutdownFailure, RuntimeShutdownReport,
    RuntimeShutdownSettlement,
    settlement::{RuntimeShutdownObservations, RuntimeTaskDisposition},
};
use std::{future::pending, sync::Arc};

fn report(history: &CallbackHistory, stop: &ShutdownSignal) -> RuntimeShutdownReport {
    RuntimeShutdownReport::from_observations(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        history.snapshot(Some(stop), &[]),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations::default(),
    )
}

async fn aborted_observer() -> RuntimeTaskRecord {
    let task = tokio::spawn(pending::<()>());
    let id = task.id();
    task.abort();
    RuntimeTaskRecord {
        task: "observer",
        id,
        abort_requested: true,
        error: Some(Arc::new(
            task.await.expect_err("the pending observer was aborted"),
        )),
        disposition: RuntimeTaskDisposition::Observed,
    }
}

#[tokio::test(start_paused = true)]
async fn unsampled_interruptions_share_the_rings_and_are_never_stop_time_evidence() {
    let (stop, _) = ShutdownSignal::channel();
    let mut history = CallbackHistory::default();
    let abort = aborted_observer().await;

    // Alternate timed and untimed entries so both kinds also face eviction.
    let limit = MAX_RECENT_PRIOR_RECORDS;
    for pair in 0..limit {
        for at in [Some(Instant::now()), None] {
            let failure = RuntimeCallbackFailure::Panicked {
                callback: "observer",
                message: format!("{pair}:{}", "x".repeat(MAX_PRIOR_PANIC_MESSAGE_BYTES)),
            };
            history.record_callback(InterruptionTime::BeforeStop { sampled_at: at }, failure);
            history.record_prior_abort(at, abort.clone());
        }
    }
    assert_eq!(history.prior.callbacks.retained.len(), limit);
    assert_eq!(history.prior.aborts.retained.len(), limit);
    assert!(history.retained_panic_capacity() <= limit * MAX_PRIOR_PANIC_MESSAGE_BYTES);
    let unsampled = (2 * limit) as u64;
    let all = unsampled * 2;
    stop.request();
    let waiting = report(&history, &stop);
    assert_eq!(waiting.prior_callback_interruptions(), all);
    assert!(waiting.callback_failures().is_empty());
    assert!(waiting.descendants().is_empty());
    assert!(waiting.latest_prior_callback_interruption_at().is_none());
    assert_eq!(waiting.unsampled_callback_failures().len(), limit / 2);
    assert_eq!(waiting.unsampled_aborts().len(), limit / 2);
    assert!(
        matches!(waiting.failure(), Some(RuntimeShutdownFailure::UnsampledInterruptions { count }) if count.get() == unsampled)
    );
    for settlement in [
        report(&history, &stop).classify(),
        report(&history, &stop).classify_assuming_owned_callbacks(),
    ] {
        assert!(matches!(settlement, RuntimeSettlement::Unsettled(_)));
    }

    // After delivery, an enclosing stop can promote timestamped entries only.
    stop.request_enclosing_since(Instant::now());
    let classified = waiting.classify_assuming_owned_callbacks();
    assert!(matches!(classified, RuntimeSettlement::Unsettled(_)));
    let frozen = classified.report();
    assert!(
        matches!(frozen.callback_history(), RuntimeCallbackHistory::Unsampled {
        unsampled_before_native_stop, min_prior_count: 0, max_prior_count,
        min_truncated_during_stop, max_truncated_during_stop
    } if unsampled_before_native_stop.get() == unsampled && max_prior_count == unsampled
        && min_truncated_during_stop == limit as u64 && max_truncated_during_stop == limit as u64)
    );
    assert_eq!(frozen.callback_failures().len(), limit / 2);
    assert_eq!(frozen.descendants().len(), limit / 2);
    assert_eq!(frozen.unsampled_callback_failures().len(), limit / 2);
    assert_eq!(frozen.unsampled_aborts().len(), limit / 2);
}

#[tokio::test(start_paused = true)]
async fn evicted_stop_time_abort_has_no_callback_identity() {
    let (stop, _) = ShutdownSignal::channel();
    let mut history = CallbackHistory::default();
    let cutoff = Instant::now();
    history.record_prior_abort(Some(cutoff), aborted_observer().await);
    for _ in 0..MAX_RECENT_PRIOR_RECORDS {
        history.record_prior_abort(None, aborted_observer().await);
    }
    let waiting = report(&history, &stop);
    stop.request_enclosing_since(cutoff);
    let RuntimeSettlement::Unsettled(unsettled) = waiting.classify_assuming_owned_callbacks()
    else {
        panic!("evicted stop-time evidence must deny cleanup")
    };
    assert!(
        matches!(unsettled.failure(), RuntimeShutdownFailure::EvictedStopInterruptions { at_least }
        if *at_least == NonZeroU64::MIN)
    );
    let report = unsettled.report();
    assert!(report.callback_failures().is_empty());
    assert!(report.descendants().is_empty());
    assert_eq!(report.unsampled_aborts().len(), MAX_RECENT_PRIOR_RECORDS);
}
