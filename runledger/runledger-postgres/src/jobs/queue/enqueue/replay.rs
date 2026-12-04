use runledger_core::jobs::{JobStage, JobStatus, JobType};
use serde_json::Value;
use sqlx::types::Uuid;

use crate::{DbTx, Result};

use super::super::super::types::{JobEnqueue, JobEnqueueDisposition, JobEnqueueOutcome};
use super::super::events::EnqueuedEventPayload;
use super::{
    PreparedEnqueue, insert_job_row_tx, job_definition_unavailable_error,
    validate_execution_resource_key,
};

/// Keyless enqueue payload used exclusively when creating a fresh job from an
/// eligible successful replay source.
///
/// Carrying no `idempotency_key` field makes keyed-replay misuse
/// unrepresentable by construction; replay idempotency belongs strictly to
/// `job_replays`.
pub(in crate::jobs) struct ReplayedJobEnqueue<'a> {
    pub(in crate::jobs) job_type: JobType<'a>,
    pub(in crate::jobs) organization_id: Option<Uuid>,
    pub(in crate::jobs) payload: &'a Value,
    pub(in crate::jobs) priority: i32,
    pub(in crate::jobs) max_attempts: i32,
    pub(in crate::jobs) timeout_seconds: i32,
    pub(in crate::jobs) execution_resource_key: Option<&'a str>,
    pub(in crate::jobs) replayed_from_job_id: Uuid,
    pub(in crate::jobs) replayed_from_run_number: i32,
    pub(in crate::jobs) replay_request_key: &'a str,
    pub(in crate::jobs) reason: &'a str,
}

/// Witness returned by an unkeyed `INSERT INTO job_queue` proving that a brand
/// new row was inserted (never resolved to an existing idempotent job).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::jobs) struct InsertedJob {
    pub(in crate::jobs) job_id: Uuid,
    pub(in crate::jobs) status: JobStatus,
    pub(in crate::jobs) run_number: i32,
}

impl InsertedJob {
    pub(in crate::jobs) const fn into_outcome(self) -> JobEnqueueOutcome {
        JobEnqueueOutcome {
            job_id: self.job_id,
            status: self.status,
            run_number: self.run_number,
            disposition: JobEnqueueDisposition::Inserted,
        }
    }
}

pub(in crate::jobs) async fn enqueue_replayed_job_tx(
    tx: &mut DbTx<'_>,
    replay: &ReplayedJobEnqueue<'_>,
) -> Result<InsertedJob> {
    if let Some(execution_resource_key) = replay.execution_resource_key {
        validate_execution_resource_key(execution_resource_key)?;
    }
    let payload = JobEnqueue {
        job_type: replay.job_type,
        organization_id: replay.organization_id,
        payload: replay.payload,
        priority: Some(replay.priority),
        max_attempts: Some(replay.max_attempts),
        timeout_seconds: Some(replay.timeout_seconds),
        next_run_at: None,
        idempotency_key: None,
        stage: Some(JobStage::Queued),
    };
    insert_job_row_tx(
        tx,
        &payload,
        &PreparedEnqueue::Unkeyed,
        replay.execution_resource_key,
        EnqueuedEventPayload::SuccessfulReplay {
            replayed_from_job_id: replay.replayed_from_job_id,
            replayed_from_run_number: replay.replayed_from_run_number,
            replay_request_key: replay.replay_request_key,
            reason: replay.reason,
        },
        JobStage::Queued.as_db_value(),
    )
    .await?
    .ok_or_else(job_definition_unavailable_error)
}
