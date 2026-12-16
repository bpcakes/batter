use batter::ConfigurationError;
use batter::runledger::native::core::jobs::{JobCompletion, JobFailure, JobType};
use batter::runledger::native::core::prelude::async_trait;
use batter::runledger::{JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler};
use serde_json::Value;
use std::time::Duration;

pub struct BatchJob {
    work_delay: Duration,
}

#[derive(Debug)]
pub enum BatchError {
    InvalidPayload,
    WorkIncomplete,
    Execution(String),
}

#[async_trait]
impl PhasedJobHandler for BatchJob {
    type Output = u64;
    type Error = BatchError;

    fn job_type(&self) -> JobType<'static> {
        JobType::new("eval.batch")
    }

    async fn work(&self, scope: JobWork<'_>, payload: Value) -> Result<Self::Output, Self::Error> {
        let _ = (scope, payload, self.work_delay);
        todo!("implement phased job work")
    }

    async fn finalize(
        &self,
        scope: JobFinalization<'_, Self::Output, Self::Error>,
    ) -> Result<JobCompletion, Self::Error> {
        let _ = scope;
        todo!("implement phased job finalization")
    }

    fn failed(&self, failure: PhasedJobFailure<Self::Output, Self::Error>) -> JobFailure {
        let _ = failure;
        todo!("classify phased job failure")
    }
}

pub fn build_handler(work_delay: Duration) -> Result<PhasedJob<BatchJob>, ConfigurationError> {
    let _ = work_delay;
    todo!("construct PhasedJob with 250ms finalization reserve")
}
