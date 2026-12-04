//! Permitted durable queue edits for one successful lease transition.
use chrono::TimeDelta;
use serde_json::Value;

use super::observe::{ChangedPart, Deadline, RowDelta, Snapshot, persisted_deadline};
use super::oracle::Evidence;

#[derive(Clone, Copy)]
pub enum QueueWrite {
    Claim,
    Heartbeat,
    Release,
    Retry,
    DeadLetter,
}

impl QueueWrite {
    /// Check the before-to-after queue write, including first-claim provenance
    /// and all columns outside the documented transition.
    pub fn matches(self, evidence: &Evidence<'_>, delay: TimeDelta) -> bool {
        let (
            Snapshot::Present { queue: old, .. },
            Snapshot::Present { queue: new, .. },
            RowDelta::Changed(parts),
        ) = (evidence.before, evidence.after, evidence.delta)
        else {
            return false;
        };
        let (deadline, columns): (&str, &[&str]) = match self {
            Self::Claim => (
                "lease_expires_at",
                &[
                    "reap_deferred_until",
                    "status",
                    "attempt",
                    "worker_id",
                    "started_at",
                    "lease_expires_at",
                    "last_heartbeat_at",
                    "claim_generation",
                ],
            ),
            Self::Heartbeat => (
                "lease_expires_at",
                &["lease_expires_at", "last_heartbeat_at"],
            ),
            Self::Release => (
                "next_run_at",
                &[
                    "reap_deferred_until",
                    "status",
                    "attempt",
                    "started_at",
                    "lease_expires_at",
                    "last_heartbeat_at",
                    "worker_id",
                    "next_run_at",
                    "status_reason",
                    "last_error_code",
                    "last_error_message",
                    "output",
                ],
            ),
            Self::Retry => (
                "next_run_at",
                &[
                    "reap_deferred_until",
                    "status",
                    "lease_expires_at",
                    "last_heartbeat_at",
                    "worker_id",
                    "next_run_at",
                    "status_reason",
                    "last_error_code",
                    "last_error_message",
                    "output",
                ],
            ),
            Self::DeadLetter => (
                "finished_at",
                &[
                    "reap_deferred_until",
                    "status",
                    "lease_expires_at",
                    "last_heartbeat_at",
                    "worker_id",
                    "finished_at",
                    "status_reason",
                    "last_error_code",
                    "last_error_message",
                    "output",
                ],
            ),
        };
        if (!matches!(self, Self::Heartbeat) && !new["reap_deferred_until"].is_null())
            || (!matches!(self, Self::DeadLetter) && parts.contains(&ChangedPart::DeadLetter))
            || parts.iter().any(|part| matches!(part, ChangedPart::QueueColumn(c) if c != "updated_at" && !columns.contains(&c.as_str())))
            || persisted_deadline(evidence.before, evidence.after, Deadline::FromTransaction(deadline), delay).is_none()
        {
            return false;
        }
        match self {
            Self::Claim => {
                let first_start = if evidence.spec.attempt == 0 {
                    &new["last_heartbeat_at"]
                } else {
                    &old["started_at"]
                };
                // Every other write omits this column above, so it must not change.
                let next_generation = old["claim_generation"]
                    .as_i64()
                    .and_then(|generation| generation.checked_add(1));
                next_generation.is_some()
                    && new["claim_generation"].as_i64() == next_generation
                    && new["last_heartbeat_at"] == new["updated_at"]
                    && new["started_at"] == *first_start
            }
            Self::Heartbeat => new["last_heartbeat_at"] == new["updated_at"],
            Self::Release => {
                let first_start = if evidence.spec.attempt == 1 {
                    &Value::Null
                } else {
                    &old["started_at"]
                };
                new["started_at"] == *first_start
                    && new.get("output").is_none()
                    && ["status_reason", "last_error_code", "last_error_message"]
                        .iter()
                        .all(|key| new[key].is_null())
            }
            Self::Retry | Self::DeadLetter => {
                new.get("output").is_none()
                    && new["status_reason"] == "LEASE_EXPIRED"
                    && new["last_error_code"] == super::artifacts::EXPIRY_CODE
                    && new["last_error_message"] == super::artifacts::EXPIRY_MESSAGE
            }
        }
    }
}
