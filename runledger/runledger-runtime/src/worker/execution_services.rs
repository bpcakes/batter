use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use batter_core::RedactedDiagnostic;
use runledger_core::jobs::{
    JobCallbackInterruption, JobExecutionError, JobExecutionServices, JobExecutionUpdate,
    JobInvocation,
};
use runledger_postgres::jobs::{
    JobLeaseIdentity, JobOrdinaryProgressUpdate, update_job_ordinary_progress_for_lease,
};
use runledger_postgres::{DbPool, Error};
use tokio::sync::Notify;
use tokio::time::{Duration, Instant, timeout_at};

use super::execution::{HANDLER_CALLBACK, HANDLER_PANIC_MESSAGE, is_lease_owner_mismatch_error};
use crate::RuntimeCallbackFailure;
use crate::settlement::TaskRegistry;

pub(super) struct LeaseExecutionServices<'a> {
    pool: &'a DbPool,
    identity: JobLeaseIdentity<'a>,
    deadline: Instant,
    invocation: JobInvocation,
    settlement: TaskRegistry,
    lease_lost: AtomicBool,
    lease_lost_notification: Notify,
}

impl<'a> LeaseExecutionServices<'a> {
    pub(super) fn new(
        pool: &'a DbPool,
        identity: JobLeaseIdentity<'a>,
        deadline: Instant,
        invocation: JobInvocation,
        settlement: TaskRegistry,
    ) -> Self {
        Self {
            pool,
            identity,
            deadline,
            invocation,
            settlement,
            lease_lost: AtomicBool::new(false),
            lease_lost_notification: Notify::new(),
        }
    }

    pub(super) fn lease_was_lost(&self) -> bool {
        self.lease_lost.load(Ordering::Acquire)
    }

    pub(super) async fn wait_for_lease_loss(&self) {
        self.lease_lost_notification.notified().await;
    }
}

#[async_trait]
impl JobExecutionServices for LeaseExecutionServices<'_> {
    fn deadline(&self) -> std::time::Instant {
        self.deadline.into_std()
    }

    fn remaining_budget(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn invocation(&self) -> Option<JobInvocation> {
        Some(self.invocation.clone())
    }

    // Recorded exactly as the worker records its own interruption of the
    // handler, and while the handler future is still live: these services are
    // borrowed by it, so every report precedes outcome persistence.
    fn record_contained_interruption(&self, interruption: JobCallbackInterruption) {
        self.settlement.record_callback(match interruption {
            JobCallbackInterruption::Panicked => RuntimeCallbackFailure::Panicked {
                callback: HANDLER_CALLBACK,
                message: HANDLER_PANIC_MESSAGE.to_owned(),
            },
            // There is no cancellation label. The worker itself cancels a
            // contained callback only by ending the invocation, which happens
            // after these services and the handler future are destroyed.
            JobCallbackInterruption::TimedOut | JobCallbackInterruption::Cancelled => {
                RuntimeCallbackFailure::TimedOut {
                    callback: HANDLER_CALLBACK,
                }
            }
        });
    }

    async fn persist_progress(
        &self,
        update: JobExecutionUpdate<'_>,
    ) -> Result<(), JobExecutionError> {
        if self.lease_was_lost() {
            return Err(JobExecutionError::LeaseLost);
        }
        if Instant::now() >= self.deadline {
            return Err(JobExecutionError::DeadlineElapsed);
        }
        let result = timeout_at(
            self.deadline,
            update_job_ordinary_progress_for_lease(
                self.pool,
                self.identity,
                &JobOrdinaryProgressUpdate {
                    progress_done: update.progress_done,
                    progress_total: update.progress_total,
                    checkpoint: update.checkpoint,
                },
            ),
        )
        .await;
        match result {
            Ok(Ok(())) => Ok(()),
            Err(_) => Err(JobExecutionError::DeadlineElapsed),
            Ok(Err(error)) if is_lease_owner_mismatch_error(&error) => {
                self.lease_lost.store(true, Ordering::Release);
                self.lease_lost_notification.notify_one();
                Err(JobExecutionError::LeaseLost)
            }
            Ok(Err(error)) => {
                if let Error::QueryError(query_error) = &error
                    && let Some(progress_error) = query_error.progress_validation_error()
                {
                    return Err(JobExecutionError::InvalidProgress(progress_error));
                }
                tracing::warn!(
                    job_id = %self.identity.job_id,
                    run_number = self.identity.run_number,
                    attempt = self.identity.attempt,
                    %error,
                    cause = %error.diagnostic_cause(),
                    "handler progress persistence failed"
                );
                Err(JobExecutionError::PersistenceFailed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shutdown::ShutdownSignal;
    use runledger_core::jobs::JobInvocationOwner;

    // Each report is one interruption of the job handler, recorded with the
    // worker's own callback name and redacted panic message.
    #[tokio::test]
    async fn contained_interruptions_are_recorded_as_job_handler_interruptions() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        let (shutdown, _stop) = ShutdownSignal::channel();
        let registry = TaskRegistry::supervised(shutdown.clone());
        let owner = JobInvocationOwner::new();
        let worker = "worker".to_owned();
        let services = LeaseExecutionServices::new(
            &pool,
            JobLeaseIdentity::new(uuid::Uuid::nil(), 1, 1, &worker),
            Instant::now() + Duration::from_secs(1),
            owner.invocation(),
            registry.clone(),
        );
        let all = [
            JobCallbackInterruption::Panicked,
            JobCallbackInterruption::TimedOut,
            JobCallbackInterruption::Cancelled,
        ];
        for interruption in all {
            services.record_contained_interruption(interruption);
        }
        assert_eq!(registry.callback_snapshot().1, 3, "prior history");

        shutdown.request();
        for interruption in all {
            services.record_contained_interruption(interruption);
        }
        let (during_stop, prior) = registry.callback_snapshot();
        assert_eq!(prior, 3);
        assert!(matches!(
            during_stop.as_slice(),
            [
                RuntimeCallbackFailure::Panicked { callback: "job_handler", message },
                RuntimeCallbackFailure::TimedOut { callback: "job_handler" },
                RuntimeCallbackFailure::TimedOut { callback: "job_handler" },
            ] if message == "Job handler panicked."
        ));
        assert!(owner.end().is_empty());
    }
}
