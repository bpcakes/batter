use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use runledger_core::jobs::{JobCompletion, JobContext, JobFailure, JobType};
use runledger_runtime::registry::JobHandler;
use serde_json::Value;

pub(super) struct CountingHandler {
    job_type: JobType<'static>,
    pub(super) runs: Arc<AtomicUsize>,
}

impl CountingHandler {
    pub(super) fn new(job_type: JobType<'static>) -> Self {
        Self {
            job_type,
            runs: Arc::default(),
        }
    }
}

#[async_trait::async_trait]
impl JobHandler for CountingHandler {
    fn job_type(&self) -> JobType<'static> {
        self.job_type
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(JobCompletion::success())
    }
}
