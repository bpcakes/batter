use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream::FuturesUnordered};
use runledger_core::jobs::{JobDeadLetterReason, JobFailure, JobTypeName};
use tracing::warn;
use uuid::Uuid;

use crate::panic_payload::panic_payload_message;

#[cfg(test)]
mod tests;

#[cfg(test)]
const OBSERVER_TIMEOUT: Duration = Duration::from_millis(100);
#[cfg(not(test))]
const OBSERVER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ObservedJob {
    pub job_id: Uuid,
    pub job_type: JobTypeName,
    pub organization_id: Option<Uuid>,
    pub run_number: i32,
    pub attempt: i32,
    pub max_attempts: i32,
    /// Per-claim lease owner (`<worker_id>/<32 lowercase hex digits>` for runtime workers).
    /// Strip the claim suffix before using this value as a bounded metric label or indexed tag.
    pub worker_id: String,
}

impl ObservedJob {
    #[must_use]
    pub fn new(
        job_id: Uuid,
        job_type: JobTypeName,
        organization_id: Option<Uuid>,
        run_number: i32,
        attempt: i32,
        max_attempts: i32,
        worker_id: impl Into<String>,
    ) -> Self {
        Self {
            job_id,
            job_type,
            organization_id,
            run_number,
            attempt,
            max_attempts,
            worker_id: worker_id.into(),
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobRunningEvent {
    pub job: ObservedJob,
}

impl JobRunningEvent {
    #[must_use]
    pub fn new(job: ObservedJob) -> Self {
        Self { job }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobSucceededEvent {
    pub job: ObservedJob,
    pub duration: Duration,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
}

impl JobSucceededEvent {
    #[must_use]
    pub fn new(
        job: ObservedJob,
        duration: Duration,
        progress_done: Option<i64>,
        progress_total: Option<i64>,
    ) -> Self {
        Self {
            job,
            duration,
            progress_done,
            progress_total,
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobContinuedEvent {
    pub job: ObservedJob,
    pub duration: Duration,
    pub next_run_number: i32,
    pub next_run_at: DateTime<Utc>,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
}

impl JobContinuedEvent {
    #[must_use]
    pub fn new(
        job: ObservedJob,
        duration: Duration,
        next_run_number: i32,
        next_run_at: DateTime<Utc>,
        progress_done: Option<i64>,
        progress_total: Option<i64>,
    ) -> Self {
        Self {
            job,
            duration,
            next_run_number,
            next_run_at,
            progress_done,
            progress_total,
        }
    }
}

/// Durably committed failure transition, authoritative for the effective retry schedule
/// (whereas [`JobFailedEvent::failure`] holds the handler's request, ignored if dead-lettered).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobFailureDisposition {
    RetryScheduled {
        retry_delay_ms: i32,
        next_run_at: DateTime<Utc>,
    },
    RetryScheduledAt {
        requested_retry_at: DateTime<Utc>,
        next_run_at: DateTime<Utc>,
    },
    DeadLettered {
        reason: JobDeadLetterReason,
    },
    Unknown,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobFailedEvent {
    pub job: ObservedJob,
    pub duration: Duration,
    pub failure: JobFailure,
    pub disposition: JobFailureDisposition,
}

impl JobFailedEvent {
    #[must_use]
    pub fn new(
        job: ObservedJob,
        duration: Duration,
        failure: JobFailure,
        disposition: JobFailureDisposition,
    ) -> Self {
        Self {
            job,
            duration,
            failure,
            disposition,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobCompletionPersistenceOperation {
    Success,
    Continuation,
    Failure,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobCompletionPersistFailedEvent {
    pub job: ObservedJob,
    pub duration: Duration,
    pub operation: JobCompletionPersistenceOperation,
    pub error: String,
}

impl JobCompletionPersistFailedEvent {
    #[must_use]
    pub fn new(
        job: ObservedJob,
        duration: Duration,
        operation: JobCompletionPersistenceOperation,
        error: impl Into<String>,
    ) -> Self {
        Self {
            job,
            duration,
            operation,
            error: error.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobLeaseReapedDisposition {
    ReleasedToPending,
    RetryScheduled {
        retry_delay_ms: i32,
        next_run_at: DateTime<Utc>,
    },
    DeadLettered {
        reason: JobDeadLetterReason,
    },
    Unknown,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobLeaseLostEvent {
    pub job: ObservedJob,
    pub duration: Duration,
    pub failure: JobFailure,
}

impl JobLeaseLostEvent {
    #[must_use]
    pub fn new(job: ObservedJob, duration: Duration, failure: JobFailure) -> Self {
        Self {
            job,
            duration,
            failure,
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobLeaseReapedEvent {
    pub job: ObservedJob,
    pub failure: JobFailure,
    pub started_without_renewal_heartbeat: bool,
    pub disposition: JobLeaseReapedDisposition,
}

impl JobLeaseReapedEvent {
    #[must_use]
    pub fn new(
        job: ObservedJob,
        failure: JobFailure,
        started_without_renewal_heartbeat: bool,
        disposition: JobLeaseReapedDisposition,
    ) -> Self {
        Self {
            job,
            failure,
            started_without_renewal_heartbeat,
            disposition,
        }
    }
}

#[async_trait]
pub trait JobLifecycleObserver: Send + Sync {
    async fn on_job_running(&self, _event: JobRunningEvent) {}

    async fn on_job_continued(&self, _event: JobContinuedEvent) {}

    async fn on_job_succeeded(&self, _event: JobSucceededEvent) {}

    async fn on_job_failed(&self, _event: JobFailedEvent) {}

    async fn on_job_completion_persist_failed(&self, _event: JobCompletionPersistFailedEvent) {}

    async fn on_job_lease_lost(&self, _event: JobLeaseLostEvent) {}

    async fn on_job_lease_reaped(&self, _event: JobLeaseReapedEvent) {}
}

#[derive(Clone, Default)]
pub struct JobLifecycleObservers {
    observers: Arc<Vec<Arc<dyn JobLifecycleObserver>>>,
    settlement: Option<crate::settlement::TaskRegistry>,
}

macro_rules! dispatch_event {
    ($method:ident, $event:ty, $callback:ident) => {
        pub(crate) async fn $method(&self, event: $event) {
            self.notify_all_observers(
                stringify!($callback),
                &event,
                &event.job,
                |observer, event| async move { observer.$callback(event).await },
            )
            .await;
        }
    };
}

impl JobLifecycleObservers {
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn from_observer(observer: impl JobLifecycleObserver + 'static) -> Self {
        Self {
            observers: Arc::new(vec![Arc::new(observer)]),
            settlement: None,
        }
    }

    #[must_use]
    pub fn from_arc_observers(observers: Vec<Arc<dyn JobLifecycleObserver>>) -> Self {
        Self {
            observers: Arc::new(observers),
            settlement: None,
        }
    }

    pub(crate) fn with_settlement(mut self, registry: crate::settlement::TaskRegistry) -> Self {
        self.settlement = Some(registry);
        self
    }

    pub(crate) fn settlement_registry(&self) -> Option<crate::settlement::TaskRegistry> {
        self.settlement.clone()
    }

    pub(crate) fn record_hook(
        &self,
        name: &'static str,
        outcome: &crate::dead_letter_hook::DeadLetterHookOutcome,
    ) {
        if let Some(registry) = &self.settlement {
            registry.record_hook(name, outcome);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.observers.is_empty()
    }

    dispatch_event!(job_running, JobRunningEvent, on_job_running);
    dispatch_event!(job_succeeded, JobSucceededEvent, on_job_succeeded);
    dispatch_event!(job_continued, JobContinuedEvent, on_job_continued);
    dispatch_event!(job_failed, JobFailedEvent, on_job_failed);
    dispatch_event!(
        job_completion_persist_failed,
        JobCompletionPersistFailedEvent,
        on_job_completion_persist_failed
    );
    dispatch_event!(job_lease_lost, JobLeaseLostEvent, on_job_lease_lost);
    dispatch_event!(job_lease_reaped, JobLeaseReapedEvent, on_job_lease_reaped);

    async fn notify_all_observers<E, F, Fut>(
        &self,
        callback_name: &'static str,
        event: &E,
        job: &ObservedJob,
        notify: F,
    ) where
        E: Clone + Sync,
        F: Fn(Arc<dyn JobLifecycleObserver>, E) -> Fut,
        Fut: Future<Output = ()> + Send,
    {
        let mut pending = FuturesUnordered::new();

        for observer in self.observers.iter() {
            let observer = Arc::clone(observer);
            let event = event.clone();
            pending.push(notify_observer(
                callback_name,
                job,
                notify(observer, event),
                self.settlement.clone(),
            ));
        }

        while let Some(failure) = pending.next().await {
            if let Some(failure) = failure
                && let Some(registry) = &self.settlement
            {
                registry.record_callback(failure);
            }
        }
    }
}

async fn notify_observer<F>(
    callback_name: &'static str,
    job: &ObservedJob,
    future: F,
    settlement: Option<crate::settlement::TaskRegistry>,
) -> Option<crate::RuntimeCallbackFailure>
where
    F: Future<Output = ()> + Send,
{
    match tokio::time::timeout(
        OBSERVER_TIMEOUT,
        crate::callback::CallbackGuard::new(future, callback_name, settlement),
    )
    .await
    {
        Ok(Ok(())) => None,
        Ok(Err(panic_payload)) => {
            let panic_message = panic_payload_message(&*panic_payload);
            warn!(
                callback_name,
                job_id = %job.job_id,
                job_type = %job.job_type,
                organization_id = ?job.organization_id,
                run_number = job.run_number,
                attempt = job.attempt,
                max_attempts = job.max_attempts,
                worker_id = %job.worker_id,
                "job lifecycle observer panicked"
            );
            Some(crate::RuntimeCallbackFailure::Panicked {
                callback: callback_name,
                message: panic_message,
            })
        }
        Err(_) => {
            warn!(
                callback_name,
                job_id = %job.job_id,
                job_type = %job.job_type,
                organization_id = ?job.organization_id,
                run_number = job.run_number,
                attempt = job.attempt,
                max_attempts = job.max_attempts,
                worker_id = %job.worker_id,
                timeout_ms = OBSERVER_TIMEOUT.as_millis(),
                "job lifecycle observer timed out"
            );
            Some(crate::RuntimeCallbackFailure::TimedOut {
                callback: callback_name,
            })
        }
    }
}
