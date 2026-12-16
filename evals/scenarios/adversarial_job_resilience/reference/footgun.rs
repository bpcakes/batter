use batter::BoxError;
use batter::runledger::native::core::jobs::{
    JobCompletion, JobExecution, JobExecutionHandler, JobFailure, JobHandler, JobType,
};
use batter::runledger::native::core::prelude::async_trait;
use serde_json::{Value, json};
use std::time::Duration;

struct NaiveSyncJob {
    work_delay: Duration,
}

#[async_trait]
impl JobExecutionHandler for NaiveSyncJob {
    fn job_type(&self) -> JobType<'static> {
        JobType::new("payments.sync")
    }

    async fn execute(
        &self,
        execution: JobExecution<'_>,
        payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        let Some(batch_id) = payload
            .get("batch_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(JobFailure::terminal(
                "payments.invalid_payload",
                "missing or empty batch_id",
            ));
        };

        let _ = execution
            .save_checkpoint(&json!({ "status": "running" }))
            .await;
        tokio::time::sleep(self.work_delay).await;
        let _ = execution
            .save_checkpoint(&json!({ "status": "done", "batch_id": batch_id }))
            .await;
        Ok(JobCompletion::success())
    }
}

pub fn build_sync_handler(work_delay: Duration) -> Result<Box<dyn JobHandler>, BoxError> {
    Ok(Box::new(NaiveSyncJob { work_delay }.into_job_handler()))
}
