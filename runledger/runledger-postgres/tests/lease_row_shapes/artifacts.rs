//! Durable attempt and event records belonging to a queue transition.
use super::cells::EntryPoint;
use super::invoke::{CLAIM_LEASE_SECONDS, RELEASE_REASON};
use super::observe::Snapshot;
use super::oracle::Evidence;
use serde_json::{Value, json};

fn key_matches(row: &Value, evidence: &Evidence<'_>, attempt: i32) -> bool {
    row["job_id"] == evidence.rows.odd().to_string()
        && row["run_number"] == evidence.spec.run_number
        && row["attempt"] == attempt
}

pub const EXPIRY_CODE: &str = "job.lease_expired";
pub const EXPIRY_MESSAGE: &str = "Job lease expired before completion.";

#[derive(Clone, Copy)]
pub enum Audit {
    Leased,
    Heartbeat,
    Requeued,
    Failed,
    RetryScheduled(i32),
    DeadLettered,
}

impl Audit {
    fn matches(self, e: &Evidence<'_>, row: &Value, queue: &Value) -> bool {
        let no_renewal = e.spec.started_without_renewal_heartbeat();
        let (kind, payload) = match self {
            Self::Leased => (
                "LEASED",
                json!({"worker_id":super::domain::CALLER,"lease_duration_seconds":CLAIM_LEASE_SECONDS}),
            ),
            Self::Heartbeat => ("HEARTBEAT", json!({"worker_id":super::domain::CALLER})),
            Self::Requeued => {
                let reason = if e.entry == EntryPoint::ReleaseUnstarted {
                    RELEASE_REASON
                } else {
                    "LEASE_EXPIRED_BEFORE_RUNNING_PERSISTED"
                };
                ("REQUEUED", json!({"reason":reason,"requeue_kind":"BASIC"}))
            }
            Self::Failed => (
                "FAILED",
                json!({"kind":"LEASE_EXPIRED", "error_code":EXPIRY_CODE, "error_message":EXPIRY_MESSAGE, "started_without_renewal_heartbeat":no_renewal}),
            ),
            Self::RetryScheduled(delay_ms) => (
                "RETRY_SCHEDULED",
                json!({"kind":"LEASE_EXPIRED", "retry_delay_ms":delay_ms,"next_run_at":queue["next_run_at"], "started_without_renewal_heartbeat":no_renewal}),
            ),
            Self::DeadLettered => (
                "DEAD_LETTERED",
                json!({"kind":"LEASE_EXPIRED","error_code":EXPIRY_CODE, "started_without_renewal_heartbeat":no_renewal}),
            ),
        };
        let stage = if matches!(self, Self::Leased) {
            &queue["stage"]
        } else {
            &Value::Null
        };
        row["event_type"] == kind
            && &row["stage"] == stage
            && row["occurred_at"] == queue["updated_at"]
            && row["progress_done"].is_null()
            && row["progress_total"].is_null()
            && row["payload"] == payload
    }
}

/// Verify the preserved history and the lease evidence in every appended event.
pub fn appended(evidence: &Evidence<'_>, attempt: i32, kinds: &[Audit]) -> bool {
    let (
        Snapshot::Present { events: old, .. },
        Snapshot::Present {
            events: new, queue, ..
        },
    ) = (evidence.before, evidence.after)
    else {
        return false;
    };
    let Some(added) = new.strip_prefix(old.as_slice()) else {
        return false;
    };
    added.len() == kinds.len()
        && added.iter().zip(kinds).all(|(row, kind)| {
            key_matches(row, evidence, attempt) && kind.matches(evidence, row, queue)
        })
}

pub fn dead_letter(e: &Evidence<'_>) -> bool {
    let (
        Snapshot::Present {
            queue: leased,
            dead_letter: prior,
            ..
        },
        Snapshot::Present {
            queue,
            dead_letter: Some(letter),
            ..
        },
    ) = (e.before, e.after)
    else {
        return false;
    };
    key_matches(letter, e, e.spec.attempt)
        && letter["job_type"] == leased["job_type"]
        && letter["organization_id"] == leased["organization_id"]
        && letter["payload_snapshot"] == leased["payload"]
        && letter.get("checkpoint_snapshot") == leased.get("checkpoint")
        && letter["error_code"] == EXPIRY_CODE
        && letter["error_message"] == EXPIRY_MESSAGE
        && letter["failed_at"] == queue["updated_at"]
        && letter["created_at"]
            == prior
                .as_ref()
                .map_or(&queue["updated_at"], |r| &r["created_at"])
                .clone()
}
pub fn released_attempt(evidence: &Evidence<'_>) -> bool {
    let (Snapshot::Present { attempts: old, .. }, Snapshot::Present { attempts: new, .. }) =
        (evidence.before, evidence.after)
    else {
        return false;
    };
    let current = |row: &Value| key_matches(row, evidence, evidence.spec.attempt);
    old.len() == new.len() + 1 && old.iter().filter(|row| !current(row)).eq(new.iter())
}

pub fn claimed_attempt(evidence: &Evidence<'_>, attempt: i32, origin: &str) -> bool {
    let (
        Snapshot::Present { attempts: old, .. },
        Snapshot::Present {
            queue,
            attempts: new,
            ..
        },
    ) = (evidence.before, evidence.after)
    else {
        return false;
    };
    let current = |row: &Value| key_matches(row, evidence, attempt);
    new.len() == old.len() + 1
        && new.iter().filter(|row| !current(row)).eq(old.iter())
        && new.iter().any(|row| {
            current(row)
                && row["claim_origin"] == origin
                && row["worker_id"] == super::domain::CALLER
                && row["leased_at"] == queue["last_heartbeat_at"]
                && row["started_at"] == queue["last_heartbeat_at"]
                && row["created_at"] == queue["last_heartbeat_at"]
                && [
                    "execution_started_persisted_at",
                    "finished_at",
                    "outcome",
                    "error_code",
                    "error_message",
                    "retry_delay_ms",
                    "requested_retry_not_before",
                    "effective_next_run_at",
                    "retry_timing_source",
                ]
                .iter()
                .all(|key| row[key].is_null())
        })
}

/// Reaping finishes exactly one attempt in the same transaction as the queue update.
pub fn finished_attempt(evidence: &Evidence<'_>, retry_delay: Option<i32>) -> bool {
    let (
        Snapshot::Present { attempts: old, .. },
        Snapshot::Present {
            queue,
            attempts: new,
            ..
        },
    ) = (evidence.before, evidence.after)
    else {
        return false;
    };
    let Some(update_time) = queue["updated_at"].as_str() else {
        return false;
    };
    if update_time
        .parse::<chrono::DateTime<chrono::Utc>>()
        .is_err()
    {
        return false;
    }
    let Some(index) = old
        .iter()
        .position(|row| key_matches(row, evidence, evidence.spec.attempt))
    else {
        return false;
    };
    let mut expected = old.clone();
    let attempt = &mut expected[index];
    attempt["finished_at"] = update_time.into();
    attempt["outcome"] = "LEASE_EXPIRED".into();
    attempt["error_code"] = EXPIRY_CODE.into();
    attempt["error_message"] = EXPIRY_MESSAGE.into();
    if let Some(delay) = retry_delay {
        attempt["retry_delay_ms"] = delay.into();
    }
    *new == expected
}
