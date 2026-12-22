use batter_core::RedactedDiagnostic;
use runledger_postgres::jobs::ReapedLeaseRecord;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::{info, warn};

mod cadence;
mod claim_cleanup_log;
mod observers;
mod terminal_hooks;

use self::cadence::ReaperNextPass;
use self::claim_cleanup_log::log_claim_cleanup;
use self::observers::ReapedObserverTasks;
use crate::ReaperError;
use crate::RuntimeLoopExit;
use crate::config::JobsConfig;
use crate::observer::JobLifecycleObservers;
use crate::registry::JobRegistry;
use crate::shutdown;

// Covers a restart or deploy of the process that registers the type, whose own reaper can still
// run the hook. A type that no reaper registers is settled once it has passed.
const UNHANDLED_DEAD_LETTER_GRACE: Duration = Duration::from_secs(600);

/// Reclaims up to [`JobsConfig::claim_batch_size`] expired leases per pass, running hooks with a
/// bounded drain on shutdown. Started final attempts of types absent from `registry` stay leased
/// for 10 minutes before this reaper dead-letters them, leaving time for a reaper with the handler.
pub async fn run_reaper_loop(
    pool: runledger_postgres::DbPool,
    registry: JobRegistry,
    config: JobsConfig,
    shutdown: watch::Receiver<bool>,
) -> RuntimeLoopExit {
    run_reaper_loop_with_observer(
        pool,
        registry,
        config,
        shutdown,
        JobLifecycleObservers::empty(),
    )
    .await
}

pub async fn run_reaper_loop_with_observer(
    pool: runledger_postgres::DbPool,
    registry: JobRegistry,
    config: JobsConfig,
    shutdown: watch::Receiver<bool>,
    observers: JobLifecycleObservers,
) -> RuntimeLoopExit {
    run_reaper_loop_initialized(
        pool,
        registry,
        config,
        shutdown,
        observers,
        None,
        crate::settlement::TaskRegistry::default(),
    )
    .await
}

pub(crate) async fn run_reaper_loop_initialized(
    pool: runledger_postgres::DbPool,
    registry: JobRegistry,
    config: JobsConfig,
    mut shutdown: watch::Receiver<bool>,
    observers: JobLifecycleObservers,
    mut startup: Option<crate::startup::LoopStartup>,
    tasks: crate::settlement::TaskRegistry,
) -> RuntimeLoopExit {
    if let Err(error) = config.validate_reaper_loop() {
        warn!(%error, "invalid jobs config; stopping reaper loop");
        return RuntimeLoopExit::InvalidConfig(error);
    }

    let registry = Arc::new(registry);
    let handled_types = registry.registered_static_types();
    let mut reaped_observer_tasks = ReapedObserverTasks::with_registry(tasks);

    crate::startup::acknowledge(&mut startup);

    loop {
        reaped_observer_tasks.drain_finished();

        if shutdown::is_requested_or_closed(&shutdown) {
            return reaper_shutdown_complete(&mut reaped_observer_tasks).await;
        }

        let next_pass = match runledger_postgres::jobs::reap_expired_leases_for_types(
            &pool,
            config.claim_batch_size,
            config.reaper_retry_delay_ms,
            &handled_types,
            UNHANDLED_DEAD_LETTER_GRACE,
        )
        .await
        {
            Ok(result) => {
                handle_successful_reap_iteration(
                    registry.as_ref(),
                    &observers,
                    &mut reaped_observer_tasks,
                    &result,
                    config.claim_batch_size,
                    &mut shutdown,
                )
                .await
            }
            Err(error) => {
                log_reap_iteration_failure(
                    config.claim_batch_size,
                    config.reaper_retry_delay_ms,
                    error,
                );
                ReaperNextPass::AfterInterval
            }
        };

        match next_pass {
            ReaperNextPass::Shutdown => {
                return reaper_shutdown_complete(&mut reaped_observer_tasks).await;
            }
            ReaperNextPass::Immediately => tokio::task::yield_now().await,
            ReaperNextPass::AfterInterval => {
                if shutdown::wait_for_request_or_timeout(&mut shutdown, config.reaper_interval)
                    .await
                {
                    return reaper_shutdown_complete(&mut reaped_observer_tasks).await;
                }
            }
        }
    }
}

async fn handle_successful_reap_iteration(
    registry: &JobRegistry,
    observers: &JobLifecycleObservers,
    reaped_observer_tasks: &mut ReapedObserverTasks,
    result: &runledger_postgres::jobs::ReapExpiredLeasesDetailedResult,
    claim_batch_size: i64,
    shutdown: &mut watch::Receiver<bool>,
) -> ReaperNextPass {
    log_reaped_leases(result.summary.processed);
    log_deferred_row_errors(result);
    log_claim_cleanup(result, claim_batch_size);

    if notify_reaped_lease_side_effects(
        registry,
        observers,
        reaped_observer_tasks,
        &result.reaped_leases,
        shutdown,
    )
    .await
        == ReaperNotificationFanoutResult::InterruptedByShutdown
    {
        return ReaperNextPass::Shutdown;
    }
    cadence::after_committed_batch(
        result,
        claim_batch_size,
        reaped_observer_tasks.is_saturated(),
    )
}

fn log_reaped_leases(reaped: i64) {
    if reaped > 0 {
        info!(reaped, "reaper reclaimed expired leases");
    }
}

fn log_reap_iteration_failure(
    batch_size: i64,
    retry_delay_ms: i32,
    source: runledger_postgres::Error,
) {
    let error = ReaperError::ReapExpiredLeases {
        batch_size,
        retry_delay_ms,
        source,
    };
    warn!(%error, cause = %error.diagnostic_cause(), "reaper iteration failed");
}

async fn notify_reaped_lease_side_effects(
    registry: &JobRegistry,
    observers: &JobLifecycleObservers,
    reaped_observer_tasks: &mut ReapedObserverTasks,
    reaped_leases: &[ReapedLeaseRecord],
    shutdown: &mut watch::Receiver<bool>,
) -> ReaperNotificationFanoutResult {
    let terminal_hook_result = terminal_hooks::notify_handlers_with_registry(
        registry,
        reaped_leases,
        shutdown,
        reaped_observer_tasks.registry(),
    )
    .await;

    if terminal_hook_result.interrupted_by_shutdown() || shutdown::is_requested_or_closed(shutdown)
    {
        return ReaperNotificationFanoutResult::InterruptedByShutdown;
    }

    reaped_observer_tasks.spawn_batch(observers, reaped_leases);
    ReaperNotificationFanoutResult::Completed
}

fn log_deferred_row_errors(result: &runledger_postgres::jobs::ReapExpiredLeasesDetailedResult) {
    for error in &result.deferred_row_errors {
        warn!(
            job_id = %error.job_id,
            run_number = error.run_number,
            attempt = error.attempt,
            error_code = %error.error_code,
            error_message = %error.error_message,
            error_sqlstate = error.sqlstate.as_deref().unwrap_or(""),
            deferred_row_error_count = result.deferred_row_error_count,
            logged_deferred_row_errors = result.deferred_row_errors.len(),
            "reaper deferred expired leased job after row-level processing error"
        );
    }

    if result.deferred_row_error_count > result.deferred_row_errors.len() {
        warn!(
            deferred_row_error_count = result.deferred_row_error_count,
            logged_deferred_row_errors = result.deferred_row_errors.len(),
            "reaper deferred additional expired leased jobs after row-level processing errors"
        );
    }
}

async fn reaper_shutdown_complete(
    reaped_observer_tasks: &mut ReapedObserverTasks,
) -> RuntimeLoopExit {
    reaped_observer_tasks.abort_for_shutdown().await;
    info!("reaper shutdown complete");
    RuntimeLoopExit::Shutdown
}

#[derive(Debug, PartialEq, Eq)]
enum ReaperNotificationFanoutResult {
    Completed,
    InterruptedByShutdown,
}

#[cfg(test)]
mod tests;
