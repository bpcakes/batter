use std::str::FromStr;

use chrono::{DateTime, Utc};
use cron::Schedule;
use runledger_postgres::jobs::JOB_SCHEDULE_MAX_JITTER_SECONDS;
use serde_json::Value;
use uuid::Uuid;

/// Catalog-owned UTC cron schedule definition synced to `job_schedules` at startup.
/// Names and cron expressions must be non-empty without surrounding whitespace, and
/// `max_jitter_seconds` must fall within `0..=`[`JOB_SCHEDULE_MAX_JITTER_SECONDS`].
///
/// ```rust
/// use runledger_runtime::catalog::CatalogJobScheduleSpec;
///
/// let payload = serde_json::json!({ "kind": "refresh" });
/// let spec = CatalogJobScheduleSpec {
///     name: "profiles.refresh.hourly",
///     job_type: "profiles.refresh",
///     cron_expr: "0 0 * * * *",
///     payload_template: &payload,
///     is_active: true,
///     organization_id: None,
///     max_jitter_seconds: 0,
///     next_fire_at: None,
/// };
///
/// assert_eq!(spec.name, "profiles.refresh.hourly");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogJobScheduleSpec<'a> {
    /// Unique schedule name. This is the global `job_schedules.name` key and
    /// must be non-empty without surrounding whitespace.
    pub name: &'a str,
    /// Job type enqueued when the schedule fires.
    /// Must be registered and effectively enabled in [`super::JobCatalog`].
    pub job_type: &'a str,
    /// UTC cron expression without surrounding whitespace.
    /// Changing this expression moves the stored cursor on sync; see [`Self::next_fire_at`].
    pub cron_expr: &'a str,
    pub payload_template: &'a Value,
    pub is_active: bool,
    pub organization_id: Option<Uuid>,
    /// Maximum deterministic jitter, in seconds, applied to future fire times.
    /// Must be between `0` and [`JOB_SCHEDULE_MAX_JITTER_SECONDS`], inclusive. Keep it below the
    /// shortest gap between cron occurrences: a larger jitter skips occurrences without a warning.
    pub max_jitter_seconds: i32,
    /// First UTC fire of a new schedule (`None` fires at once). A changed `cron_expr` moves an
    /// existing schedule here if this is in the future, else to the new cron's next occurrence
    /// unless a run is already due, which then fires first; an unchanged one keeps its cursor.
    pub next_fire_at: Option<DateTime<Utc>>,
}

impl<'a> CatalogJobScheduleSpec<'a> {
    pub(super) fn validate_shape(&self) -> Result<(), &'static str> {
        if self.name.trim().is_empty() {
            return Err("name");
        }
        if self.name != self.name.trim() {
            return Err("name");
        }
        if self.job_type.trim().is_empty() {
            return Err("job_type");
        }
        if self.cron_expr.trim().is_empty() {
            return Err("cron_expr");
        }
        if self.cron_expr != self.cron_expr.trim() {
            return Err("cron_expr");
        }
        if Schedule::from_str(self.cron_expr).is_err() {
            return Err("cron_expr");
        }
        if self.max_jitter_seconds < 0 {
            return Err("max_jitter_seconds");
        }
        if self.max_jitter_seconds > JOB_SCHEDULE_MAX_JITTER_SECONDS {
            return Err("max_jitter_seconds");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredCatalogJobScheduleSpec {
    pub name: String,
    pub job_type: String,
    pub cron_expr: String,
    pub payload_template: Value,
    pub is_active: bool,
    pub organization_id: Option<Uuid>,
    pub max_jitter_seconds: i32,
    pub next_fire_at: Option<DateTime<Utc>>,
}

impl<'a> From<&CatalogJobScheduleSpec<'a>> for StoredCatalogJobScheduleSpec {
    fn from(spec: &CatalogJobScheduleSpec<'a>) -> Self {
        Self {
            name: spec.name.to_owned(),
            job_type: spec.job_type.to_owned(),
            cron_expr: spec.cron_expr.to_owned(),
            payload_template: spec.payload_template.clone(),
            is_active: spec.is_active,
            organization_id: spec.organization_id,
            max_jitter_seconds: spec.max_jitter_seconds,
            next_fire_at: spec.next_fire_at,
        }
    }
}

impl StoredCatalogJobScheduleSpec {
    pub(super) fn as_spec(&self) -> CatalogJobScheduleSpec<'_> {
        CatalogJobScheduleSpec {
            name: &self.name,
            job_type: &self.job_type,
            cron_expr: &self.cron_expr,
            payload_template: &self.payload_template,
            is_active: self.is_active,
            organization_id: self.organization_id,
            max_jitter_seconds: self.max_jitter_seconds,
            next_fire_at: self.next_fire_at,
        }
    }
}
