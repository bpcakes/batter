use runledger_core::jobs::{JobStage, JobType};
use runledger_postgres::jobs::JobEnqueue;
use serde_json::Value;

#[path = "job_definition.rs"]
mod job_definition;

pub(crate) use job_definition::register_jobs;

pub(crate) fn queued_job<'a>(job_type: JobType<'a>, payload: &'a Value) -> JobEnqueue<'a> {
    JobEnqueue {
        job_type,
        organization_id: None,
        payload,
        priority: None,
        max_attempts: None,
        timeout_seconds: None,
        next_run_at: None,
        idempotency_key: None,
        stage: Some(JobStage::Queued),
    }
}
