use batter::BoxError;
use batter::command::CommandCause;
use batter::operation::PhasedFailure;
use batter::runledger::native::core::jobs::{
    JobCompletion, JobExecutionError, JobFailure, JobHandler, JobType,
};
use batter::runledger::native::core::prelude::async_trait;
use batter::runledger::{JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler};
use serde_json::{Value, json};
use std::time::Duration;

struct PaymentSyncJob {
    work_delay: Duration,
}

#[derive(Debug)]
enum SyncError {
    InvalidPayload,
    TimedOut,
    Execution,
}

impl From<JobExecutionError> for SyncError {
    fn from(_error: JobExecutionError) -> Self {
        Self::Execution
    }
}

#[async_trait]
impl PhasedJobHandler for PaymentSyncJob {
    type Output = String;
    type Error = SyncError;

    fn job_type(&self) -> JobType<'static> {
        JobType::new("payments.sync")
    }

    async fn work(&self, scope: JobWork<'_>, payload: Value) -> Result<Self::Output, Self::Error> {
        let batch_id = payload
            .get("batch_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or(SyncError::InvalidPayload)?
            .to_owned();
        scope
            .execution()
            .save_checkpoint(&json!({ "status": "running" }))
            .await?;
        tokio::time::sleep(self.work_delay).await;
        Ok(batch_id)
    }

    async fn finalize(
        &self,
        scope: JobFinalization<'_, Self::Output, Self::Error>,
    ) -> Result<JobCompletion, Self::Error> {
        match scope.work().classify() {
            Ok(batch_id) => {
                scope
                    .execution()
                    .save_checkpoint(&json!({ "status": "done", "batch_id": batch_id }))
                    .await?;
                Ok(JobCompletion::success())
            }
            Err(phase_err) => {
                if !matches!(
                    phase_err.returned_result(),
                    Err(CommandCause::Failed(SyncError::InvalidPayload))
                ) {
                    scope
                        .execution()
                        .save_checkpoint(&json!({ "status": "timed_out" }))
                        .await?;
                }
                Err(SyncError::TimedOut)
            }
        }
    }

    fn failed(&self, failure: PhasedJobFailure<Self::Output, Self::Error>) -> JobFailure {
        match failure {
            PhasedJobFailure::Rejected(_) => {
                JobFailure::retryable("payments.phases_rejected", "invocation phases unavailable")
            }
            PhasedJobFailure::Phases(PhasedFailure::Report(report)) => {
                match report.work().classify() {
                    Err(phase_err)
                        if matches!(
                            phase_err.returned_result(),
                            Err(CommandCause::Failed(SyncError::InvalidPayload))
                        ) =>
                    {
                        JobFailure::terminal("payments.invalid_payload", "missing or empty batch_id")
                    }
                    _ => JobFailure::retryable("payments.sync_timed_out", "sync work did not finish"),
                }
            }
            PhasedJobFailure::Phases(PhasedFailure::Coordinator(_)) => {
                JobFailure::retryable("payments.coordinator_failed", "phase coordinator failed")
            }
        }
    }
}

pub fn build_sync_handler(work_delay: Duration) -> Result<Box<dyn JobHandler>, BoxError> {
    let handler = PhasedJob::new(PaymentSyncJob { work_delay }, Duration::from_millis(200))?;
    Ok(Box::new(handler))
}
