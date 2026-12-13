use chrono::Utc;
use clap::Parser;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use runledger_core::jobs::{JobStage, JobStatus, JobTypeName};
use runledger_postgres::jobs::JobQueueRecord;
use uuid::Uuid;

use crate::{app::App, config::Config};

pub(crate) fn test_app() -> App {
    App::new(
        Config::try_parse_from([
            "runledger-tui",
            "--database-url",
            "postgres://example/runledger",
        ])
        .expect("valid test configuration"),
    )
}

pub(crate) fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub(crate) fn job_record_with_payload(id: Uuid, payload: serde_json::Value) -> JobQueueRecord {
    let now = Utc::now();
    JobQueueRecord {
        id,
        job_type: JobTypeName::new("jobs.test").expect("valid job type"),
        organization_id: None,
        payload,
        status: JobStatus::Pending,
        priority: 0,
        run_number: 1,
        attempt: 0,
        max_attempts: 3,
        timeout_seconds: 300,
        next_run_at: now,
        lease_expires_at: None,
        last_heartbeat_at: None,
        worker_id: None,
        started_at: None,
        finished_at: None,
        stage: JobStage::Queued,
        progress_done: None,
        progress_total: None,
        progress_pct: None,
        checkpoint: None,
        output: None,
        idempotency_key: None,
        status_reason: None,
        last_error_code: None,
        last_error_message: None,
        created_at: now,
        updated_at: now,
    }
}
