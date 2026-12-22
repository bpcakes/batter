use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobType, JobTypeName};
use serde_json::Value;
use sqlx::types::Uuid;

/// Maximum accepted schedule jitter in seconds; larger values are rejected by persistence.
pub const JOB_SCHEDULE_MAX_JITTER_SECONDS: i32 = 86_400;

#[derive(Clone, Debug)]
pub struct JobScheduleRecord {
    pub id: Uuid,
    pub name: String,
    pub job_type: JobTypeName,
    pub organization_id: Option<Uuid>,
    /// JSON payload template copied into each scheduled job before runtime
    /// schedule metadata is merged.
    pub payload_template: Value,
    /// UTC cron expression used by the runtime scheduler.
    pub cron_expr: String,
    /// Whether the scheduler may claim this schedule; preserved on upsert conflict (use
    /// `set_job_schedule_active` to toggle).
    pub is_active: bool,
    pub max_jitter_seconds: i32,
    pub next_fire_at: DateTime<Utc>,
}

/// Input for upserting a UTC cron schedule by `name`; `organization_id`, `is_active`, and
/// unchanged `next_fire_at` cursors are preserved on conflict.
/// Rejects blank/padded names or crons, invalid `cron::Schedule` expressions, and jitter
/// below `0` or above [`JOB_SCHEDULE_MAX_JITTER_SECONDS`].
#[derive(Clone, Debug)]
pub struct JobScheduleUpsert<'a> {
    /// Stable unique schedule name without surrounding whitespace.
    pub name: &'a str,
    pub job_type: JobType<'a>,
    /// Optional organization scope for enqueued jobs on first insert.
    pub organization_id: Option<Uuid>,
    pub payload_template: &'a Value,
    /// UTC cron expression without surrounding whitespace, validated on upsert
    /// and parsed again when the schedule fires.
    pub cron_expr: &'a str,
    /// Whether the runtime scheduler should claim this schedule on first insert.
    pub is_active: bool,
    /// Fire cursor of a new schedule. A changed cron moves an existing schedule here if this is in
    /// the future, else to the new cron's next occurrence (without jitter) unless a run is already
    /// due, which then fires first.
    pub next_fire_at: DateTime<Utc>,
    /// Maximum deterministic jitter applied when materializing a due schedule, capped at
    /// [`JOB_SCHEDULE_MAX_JITTER_SECONDS`]. Keep it below the shortest gap between cron
    /// occurrences: a larger jitter skips occurrences without a warning.
    pub max_jitter_seconds: i32,
}

#[derive(Clone, Debug)]
pub struct JobScheduleCatalogSyncEntry<'a> {
    /// Schedule definition to upsert; unlike plain upserts, catalog sync applies `is_active`
    /// on both inserts and conflicts while the job definition is enabled.
    pub upsert: JobScheduleUpsert<'a>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct JobScheduleCatalogSyncReport {
    pub synced_schedule_names: Vec<String>,
    /// Entries requested active but stored inactive because their job definition is disabled.
    pub disabled_definition_schedule_names: Vec<String>,
}
