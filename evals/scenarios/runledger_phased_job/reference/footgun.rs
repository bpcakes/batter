use batter::ConfigurationError;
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
        if let Ok(count) = scope.work().classify() {
            scope
                .execution()
                .save_checkpoint(&json!({ "stage": "settled", "count": *count }))
                .await?;
        }
        Ok(JobCompletion::success())
    }

    fn failed(&self, _failure: PhasedJobFailure<Self::Output, Self::Error>) -> JobFailure {
        JobFailure::terminal("eval.failed", "batch job failed")
    }
}

pub fn build_handler(work_delay: Duration) -> Result<PhasedJob<BatchJob>, ConfigurationError> {
    PhasedJob::new(BatchJob { work_delay }, Duration::from_millis(250))
}
