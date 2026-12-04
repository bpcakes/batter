use chrono::{TimeZone, Utc};
use runledger_core::jobs::{JobStage, JobType};
use serde_json::json;

use super::{JobEnqueue, PreparedEnqueue, canonical_job_enqueue_request_v1};

#[test]
fn prepared_enqueue_correlates_key_and_canonical_request() {
    let payload = json!({"kind": "prepared"});
    let mut enqueue = JobEnqueue {
        job_type: JobType::new("jobs.test.prepared"),
        organization_id: None,
        payload: &payload,
        priority: None,
        max_attempts: None,
        timeout_seconds: None,
        next_run_at: None,
        idempotency_key: Some("prepared-key"),
        stage: None,
    };

    let prepared = PreparedEnqueue::new(&enqueue, JobStage::Queued.as_db_value(), None)
        .expect("prepare keyed enqueue");
    let PreparedEnqueue::Keyed(prepared) = prepared else {
        panic!("keyed enqueue must carry its canonical request");
    };
    assert_eq!(prepared.idempotency_key, "prepared-key");
    assert_eq!(prepared.enqueue_request["payload"], payload);

    enqueue.idempotency_key = None;
    assert!(matches!(
        PreparedEnqueue::new(&enqueue, JobStage::Queued.as_db_value(), None)
            .expect("prepare unkeyed enqueue"),
        PreparedEnqueue::Unkeyed
    ));
}

#[test]
fn canonical_job_enqueue_request_v1_matches_golden_snapshot() {
    let payload = json!({"kind": "golden"});
    let enqueue = JobEnqueue {
        job_type: JobType::new("jobs.test.golden"),
        organization_id: None,
        payload: &payload,
        priority: Some(10),
        max_attempts: Some(3),
        timeout_seconds: Some(30),
        next_run_at: Some(
            Utc.with_ymd_and_hms(2026, 5, 22, 10, 30, 45)
                .single()
                .expect("valid timestamp"),
        ),
        idempotency_key: Some("job-golden"),
        stage: Some(JobStage::Scheduled),
    };

    let canonical =
        canonical_job_enqueue_request_v1(&enqueue, JobStage::Scheduled.as_db_value(), None)
            .expect("canonicalize job enqueue");

    assert_eq!(
        canonical,
        json!({
            "payload": {"kind": "golden"},
            "priority": 10,
            "max_attempts": 3,
            "timeout_seconds": 30,
            "next_run_at": "2026-05-22T10:30:45.000000Z",
            "stage": "scheduled"
        })
    );
}
