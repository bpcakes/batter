//! Library-owned recurring maintenance. Batter owns the serial schedule, the
//! per-run budget, startup acknowledgement and shutdown ordering; this example
//! owns only the bounded operations and what they mean. Durable work across
//! process death belongs in Runledger.
mod support;

use batter::{
    BoxError,
    lifecycle::{
        Fatal, ProcessAdmissionError, ProcessCapacity, ProcessHandle, ProcessReceipt,
        RunningSupervisor, ShutdownFailure, ShutdownSuccess, Supervisor,
    },
    operation::OperationContext,
    periodic::{
        PeriodicPolicy, PeriodicReader, PeriodicRun, PeriodicShutdown, PeriodicStartup,
        register_periodic_in,
    },
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const PRUNE_INTERVAL: Duration = Duration::from_millis(200);
const RENEWAL_INTERVAL: Duration = Duration::from_millis(150);
const RUN_BUDGET: Duration = Duration::from_millis(500);
const RENEWAL_INITIALIZATION: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
#[error("maintenance store is temporarily unavailable")]
struct StoreUnavailable;

#[derive(Default)]
struct Store {
    entries: Mutex<BTreeMap<u64, u64>>,
    clock: AtomicU64,
    pruned: AtomicU64,
    unavailable_until: AtomicU64,
}

impl Store {
    fn insert(&self, id: u64, lifetime: u64) {
        let expires_at = self.clock.load(Ordering::Acquire) + lifetime;
        self.entries
            .lock()
            .expect("store is not poisoned")
            .insert(id, expires_at);
    }

    fn prune(&self) -> Result<u64, StoreUnavailable> {
        let now = self.clock.fetch_add(1, Ordering::AcqRel) + 1;
        if now <= self.unavailable_until.load(Ordering::Acquire) {
            return Err(StoreUnavailable);
        }
        let mut entries = self.entries.lock().expect("store is not poisoned");
        let expired: Vec<u64> = entries
            .iter()
            .filter(|(_, expires_at)| **expires_at <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            entries.remove(id);
        }
        let removed = expired.len() as u64;
        self.pruned.fetch_add(removed, Ordering::Release);
        Ok(removed)
    }
}

#[derive(Default)]
struct Lease {
    generation: AtomicU64,
}

async fn prune(scope: OperationContext, store: Arc<Store>) -> PeriodicRun<StoreUnavailable> {
    scope.check().map_err(|_| StoreUnavailable)?;
    let removed = store.prune()?;
    tracing::debug!(removed, "pruned expired entries");
    Ok(())
}

async fn renew(scope: OperationContext, lease: Arc<Lease>) -> PeriodicRun<StoreUnavailable> {
    scope.check().map_err(|_| StoreUnavailable)?;
    let generation = lease.generation.fetch_add(1, Ordering::AcqRel) + 1;
    tracing::debug!(generation, "renewed lease");
    Ok(())
}

struct Observed {
    success: ShutdownSuccess,
    pruning: PeriodicReader,
    renewal: PeriodicReader,
    prunings_during_drain: u64,
    renewals_during_drain: u64,
    pruned_entries: u64,
}

struct Progress {
    prunings: u64,
    renewals: u64,
}

struct DemonstrationFailure {
    body: Option<BoxError>,
    shutdown: Option<ShutdownFailure>,
}

impl std::fmt::Display for DemonstrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("maintenance demonstration or shutdown failed")
    }
}

impl std::fmt::Debug for DemonstrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for DemonstrationFailure {}

fn complete(
    body: Result<Progress, BoxError>,
    shutdown: Result<ShutdownSuccess, ShutdownFailure>,
) -> Result<(Progress, ShutdownSuccess), BoxError> {
    match (body, shutdown) {
        (Ok(progress), Ok(success)) => Ok((progress, success)),
        (body, shutdown) => {
            let failure = DemonstrationFailure {
                body: body.err(),
                shutdown: shutdown.err(),
            };
            tracing::warn!(
                body_failed = failure.body.is_some(),
                shutdown_failed = failure.shutdown.is_some(),
                "maintenance demonstration did not complete successfully"
            );
            Err(Box::new(failure))
        }
    }
}

async fn work_window(
    running: &RunningSupervisor,
    process: &ProcessHandle,
    store: &Arc<Store>,
    pruning: &PeriodicReader,
    renewal: &PeriodicReader,
    window: Duration,
) -> Result<(Progress, Option<ProcessReceipt<(), StoreUnavailable>>), BoxError> {
    let progress = |pruning: &PeriodicReader, renewal: &PeriodicReader| Progress {
        prunings: pruning.snapshot().invocations,
        renewals: renewal.snapshot().succeeded,
    };
    if running.status().wait_ready().await.is_err() {
        return Ok((progress(pruning, renewal), None));
    }
    let writing = store.clone();
    let receipt = match process.try_spawn("entries.write", move |scope| async move {
        for id in 0..8u64 {
            writing.insert(id, 2);
            tokio::time::sleep(Duration::from_millis(100)).await;
            if scope.signal().is_draining() {
                break;
            }
        }
        scope.signal().draining().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        writing.insert(100, 1);
        Ok::<_, Fatal<StoreUnavailable>>(())
    }) {
        Ok(receipt) => Some(receipt),
        Err(ProcessAdmissionError::Closed) => None,
        Err(error) => return Err(Box::new(error)),
    };
    tokio::time::sleep(window).await;
    Ok((progress(pruning, renewal), receipt))
}

async fn demonstrate(window: Duration, signals: SignalHandling) -> Result<Observed, BoxError> {
    let signals = signals == SignalHandling::Enabled;
    let store = Arc::new(Store::default());
    store.unavailable_until.store(2, Ordering::Release);
    let lease = Arc::new(Lease::default());
    let mut supervisor =
        Supervisor::with_process_capacity(support::shutdown_budget(), ProcessCapacity::new(4)?);
    if signals {
        support::register_signals(&mut supervisor)?;
    }
    let pruning = register_periodic_in(
        &mut supervisor,
        "storage.pruning",
        PeriodicPolicy::new(
            PRUNE_INTERVAL,
            RUN_BUDGET,
            PeriodicStartup::immediate(),
            PeriodicShutdown::StopAtDrain,
        )?,
        {
            let store = store.clone();
            move |scope| prune(scope, store.clone())
        },
    )?;
    let renewal = register_periodic_in(
        &mut supervisor,
        "lease.renewal",
        PeriodicPolicy::new(
            RENEWAL_INTERVAL,
            RUN_BUDGET,
            PeriodicStartup::after_first_success(RENEWAL_INITIALIZATION)?,
            PeriodicShutdown::SupportThroughDrain,
        )?,
        {
            let lease = lease.clone();
            move |scope| renew(scope, lease.clone())
        },
    )?;
    let process = supervisor
        .process_handle()
        .expect("configured process capacity");
    let running = supervisor.start();
    let window = work_window(&running, &process, &store, &pruning, &renewal, window).await;
    let shutdown = running.shutdown_checked().await;
    let body = match window {
        Ok((progress, Some(receipt))) => receipt
            .wait()
            .await
            .map(|()| progress)
            .map_err(|error| Box::new(error) as BoxError),
        Ok((progress, None)) => Ok(progress),
        Err(error) => Err(error),
    };
    let (progress, success) = complete(body, shutdown)?;
    Ok(Observed {
        prunings_during_drain: pruning.snapshot().invocations - progress.prunings,
        renewals_during_drain: renewal.snapshot().succeeded - progress.renewals,
        pruned_entries: store.pruned.load(Ordering::Acquire),
        success,
        pruning,
        renewal,
    })
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    std::panic::set_hook(batter::redacting_panic_hook());
    tracing_subscriber::fmt().with_target(false).try_init()?;
    let observed = demonstrate(Duration::from_millis(900), SignalHandling::Enabled).await?;
    let pruning = observed.pruning.snapshot();
    let renewal = observed.renewal.snapshot();
    tracing::info!(
        prune_invocations = pruning.invocations,
        prune_failures = pruning.recoverable_failures,
        prune_unsampled = pruning.unsampled_failures,
        pruned_entries = observed.pruned_entries,
        prunings_during_drain = observed.prunings_during_drain,
        renewals = renewal.succeeded,
        renewals_during_drain = observed.renewals_during_drain,
        "maintenance finished"
    );
    for record in &observed.success.report().periodic {
        tracing::info!(
            component = record.name,
            invocations = record.summary.invocations,
            ?record.summary.completion,
            "retained periodic evidence"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use batter::periodic::PeriodicCompletion;

    #[tokio::test(start_paused = true)]
    async fn support_renews_through_drain_while_pruning_stops_at_it() {
        let observed = demonstrate(Duration::from_millis(875), SignalHandling::Disabled)
            .await
            .expect("the bounded demonstration completes successfully");
        assert_eq!(observed.prunings_during_drain, 0);
        assert_eq!(observed.renewals_during_drain, 2);
        let pruning = observed.pruning.snapshot();
        assert_eq!(pruning.invocations, 5);
        assert!(observed.pruned_entries > 0);
        assert_eq!(pruning.recoverable_failures, 2);
        assert_eq!(pruning.unsampled_failures, 0);
        assert_eq!(pruning.first_failure.unwrap().invocation, 1);
        assert!(pruning.terminal_failure.is_none());
        for record in &observed.success.report().periodic {
            assert_eq!(record.summary.completion, PeriodicCompletion::Stopped);
        }
        assert!(
            !format!("{:?}", observed.success.report())
                .contains("maintenance store is temporarily unavailable")
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SignalHandling {
    Enabled,
    #[cfg(test)]
    Disabled,
}
