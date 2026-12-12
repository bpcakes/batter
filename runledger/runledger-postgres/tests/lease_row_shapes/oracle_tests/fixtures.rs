//! Test records shared by the oracle's independent failure scenarios.
use super::super::{artifacts, domain, invoke, seed};
use super::{
    JobLeaseState, JobStage, JobStatus, ReadBack, ReapReceipt, ReapedDisposition, Snapshot, Uuid,
};
use runledger_core::jobs::JobTypeName;
use runledger_postgres::jobs::{
    ClaimedJob, JobAttemptNumber, JobLeaseOwner, JobQueueRecord, test_support::claimed_job,
};

pub(super) fn receipt(id: Uuid, attempt: i32, generation: i64) -> ClaimedJob {
    let heartbeat = "2026-01-01T00:00:01Z".parse().expect("fixture heartbeat");
    let record = JobQueueRecord {
        id,
        run_number: 1,
        max_attempts: 3,
        stage: JobStage::Queued,
        lease: JobLeaseState::Leased {
            reap_eligibility: runledger_postgres::jobs::ReapEligibility::OnExpiry,
            attempt: JobAttemptNumber::new(attempt).expect("positive fixture attempt"),
            owner: JobLeaseOwner::new(domain::CALLER).expect("fixture owner"),
            started_at: if attempt == 1 {
                heartbeat
            } else {
                "2001-02-03T04:05:06Z".parse().expect("first claim")
            },
            heartbeat,
            expiry: heartbeat + chrono::TimeDelta::seconds(30),
        },
        job_type: JobTypeName::new(seed::JOB_TYPE).expect("fixture job type"),
        organization_id: None,
        payload: serde_json::json!({}),
        priority: 0,
        timeout_seconds: 60,
        progress_done: None,
        progress_total: None,
        progress_pct: None,
        checkpoint: None,
        output: None,
        idempotency_key: None,
        status_reason: None,
        last_error_code: None,
        last_error_message: None,
        created_at: heartbeat,
        updated_at: heartbeat,
    };
    claimed_job(record, generation).expect("leased fixture")
}

pub(super) fn retry_scheduled(id: Uuid, owner: &str) -> ReapReceipt {
    ReapReceipt {
        job_type: JobTypeName::new(seed::JOB_TYPE).expect("fixture job type"),
        max_attempts: 3,
        organization: None,
        checkpoint: None,
        failure: runledger_core::jobs::JobFailure::lease_expired(
            artifacts::EXPIRY_CODE,
            artifacts::EXPIRY_MESSAGE,
        ),
        started_without_renewal_heartbeat: false,
        id,
        run: 1,
        attempt: 1,
        owner: owner.into(),
        disposition: ReapedDisposition::RetryScheduled {
            retry_delay_ms: invoke::REAPER_RETRY_DELAY_MS,
            next_run_at: "2026-01-01T00:01:01Z".parse().expect("fixture deadline"),
        },
    }
}

pub(super) fn leased(attempt: i32) -> ReadBack {
    ReadBack::Decodes {
        stage: JobStage::Queued,
        status: JobStatus::Leased,
        run_number: 1,
        owner: Some(domain::CALLER.into()),
        attempt,
        max_attempts: 3,
    }
}

pub(super) fn pending(attempt: i32) -> ReadBack {
    ReadBack::Decodes {
        stage: JobStage::Queued,
        status: JobStatus::Pending,
        run_number: 1,
        owner: None,
        attempt,
        max_attempts: 3,
    }
}

pub(super) fn snapshot(queue: serde_json::Value, events: &str, sampled_at: &str) -> Snapshot {
    Snapshot::Present {
        dead_letter: None,
        queue,
        attempts: vec![],
        events: serde_json::from_str(events).expect("fixture events"),
        deferral_statement_at: None,
        sampled_at: sampled_at.parse().expect("valid fixture timestamp"),
    }
}

/// Non-lease columns shared by the synthetic claim's before and after rows.
pub(super) fn claim_queue(columns: serde_json::Value) -> serde_json::Value {
    let mut raw = serde_json::json!({
        "reap_deferred_until":null, "job_type":seed::JOB_TYPE, "organization_id":null, "priority":0, "payload":{}, "timeout_seconds":60,
        "progress_done":null, "progress_total":null, "progress_pct":null,
        "idempotency_key":null, "status_reason":null, "last_error_code":null, "last_error_message":null,
        "created_at":"2026-01-01T00:00:01Z",
    });
    raw.as_object_mut()
        .expect("queue object")
        .extend(columns.as_object().expect("columns").clone());
    raw
}
