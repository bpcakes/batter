use batter::ConfigurationError;
use batter::command::CommandCause;
use batter::operation::PhasedFailure;
use batter::runledger::native::core::jobs::{JobCompletion, JobExecutionError, JobFailure, JobType};
use batter::runledger::native::core::prelude::async_trait;
use batter::runledger::{JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler};
use serde_json::{Value, json};
use std::time::Duration;

pub struct BatchJob {
    work_delay: Duration,
}

#[derive(Debug)]
pub enum BatchError {
    InvalidPayload,
    WorkIncomplete,
    Execution(JobExecutionError),
}

impl From<JobExecutionError> for BatchError {
    fn from(error: JobExecutionError) -> Self {
        Self::Execution(error)
    }
}

#[async_trait]
impl PhasedJobHandler for BatchJob {
    type Output = u64;
    type Error = BatchError;

    fn job_type(&self) -> JobType<'static> {
        JobType::new("eval.batch")
    }

    async fn work(&self, scope: JobWork<'_>, payload: Value) -> Result<Self::Output, Self::Error> {
        scope
            .execution()
            .save_checkpoint(&json!({ "stage": "started" }))
            .await?;
        tokio::time::sleep(self.work_delay).await;
        let count = payload
            .get("count")
            .and_then(Value::as_u64)
            .ok_or(BatchError::InvalidPayload)?;
        Ok(count)
    }

    async fn finalize(
        &self,
        scope: JobFinalization<'_, Self::Output, Self::Error>,
    ) -> Result<JobCompletion, Self::Error> {
        match scope.work().classify() {
            Ok(count) => {
                scope
                    .execution()
                    .save_checkpoint(&json!({ "stage": "settled", "count": *count }))
                    .await?;
                Ok(JobCompletion::success())
            }
            Err(_) => {
                scope
                    .execution()
                    .save_checkpoint(&json!({ "stage": "interrupted" }))
                    .await?;
                Err(BatchError::WorkIncomplete)
            }
        }
    }

    fn failed(&self, failure: PhasedJobFailure<Self::Output, Self::Error>) -> JobFailure {
        match failure {
            PhasedJobFailure::Rejected(_) => {
                JobFailure::retryable("eval.phases_rejected", "invocation phases unavailable")
            }
            PhasedJobFailure::Phases(PhasedFailure::Report(report)) => match report.work().classify() {
                Err(phase_err)
                    if matches!(
                        phase_err.returned_result(),
                        Err(CommandCause::Failed(BatchError::InvalidPayload))
                    ) =>
                {
                    JobFailure::terminal("eval.invalid_payload", "payload missing numeric count")
                }
                _ => JobFailure::retryable("eval.work_incomplete", "work phase did not complete"),
            },
            PhasedJobFailure::Phases(PhasedFailure::Coordinator(_)) => {
                JobFailure::retryable("eval.coordinator_failed", "phase coordinator failed")
            }
        }
    }
}

pub fn build_handler(work_delay: Duration) -> Result<PhasedJob<BatchJob>, ConfigurationError> {
    PhasedJob::new(BatchJob { work_delay }, Duration::from_millis(250))
}
