use chrono::{DateTime, SubsecRound as _, Utc};

use crate::{DbTx, Error, Result};

use super::super::types::{JobScheduleRecord, JobScheduleUpsert};
use super::row::{JobScheduleRow, job_schedule_from_row};
use super::validation::next_cron_occurrence;

#[derive(Clone, Copy)]
pub(super) enum ScheduleActiveStatePolicy {
    PreserveStored,
    ApplyRequested,
}

impl ScheduleActiveStatePolicy {
    fn conflict_set_clause(self) -> &'static str {
        match self {
            Self::PreserveStored => "",
            Self::ApplyRequested => "is_active = EXCLUDED.is_active,",
        }
    }

    fn owed_run_active_condition(self) -> &'static str {
        match self {
            Self::PreserveStored => "job_schedules.is_active",
            Self::ApplyRequested => "job_schedules.is_active AND EXCLUDED.is_active",
        }
    }
}

pub(super) async fn persist_job_schedule_tx(
    tx: &mut DbTx<'_>,
    payload: &JobScheduleUpsert<'_>,
    active_state_policy: ScheduleActiveStatePolicy,
    error_context: &str,
) -> Result<JobScheduleRecord> {
    // This fragment is selected solely by the private enum above. Omitting the
    // assignment for PreserveStored keeps the ordinary upsert's conflict SQL
    // shape intact, including UPDATE OF trigger and column-privilege behavior.
    let sql = format!(
        "INSERT INTO job_schedules (
            name,
            job_type,
            organization_id,
            payload_template,
            cron_expr,
            timezone,
            is_active,
            next_fire_at,
            max_jitter_seconds
         )
         VALUES ($1, $2, $3, $4::jsonb, $5, 'UTC', $6, $7, $8)
         ON CONFLICT (name)
         DO UPDATE
            SET job_type = EXCLUDED.job_type,
                payload_template = EXCLUDED.payload_template,
                next_fire_at = CASE
                    WHEN job_schedules.cron_expr IS DISTINCT FROM EXCLUDED.cron_expr
                     AND NOT (
                         {}
                         AND job_schedules.next_fire_at <= $10
                         AND NOT $11
                     )
                    THEN $9
                    ELSE job_schedules.next_fire_at
                END,
                cron_expr = EXCLUDED.cron_expr,
                timezone = EXCLUDED.timezone,
                {}
                max_jitter_seconds = EXCLUDED.max_jitter_seconds,
                updated_at = now()
         RETURNING
            id,
            name,
            job_type,
            organization_id,
            payload_template,
            cron_expr,
            is_active,
            max_jitter_seconds,
            next_fire_at",
        active_state_policy.owed_run_active_condition(),
        active_state_policy.conflict_set_clause(),
    );

    // One microsecond-aligned reading decides both what is due and what comes next using
    // application time; SQL now() is transaction start, so a run falling due in a wait would drop.
    let now = Utc::now().trunc_subsecs(6);
    let requested_future_start = payload.next_fire_at.trunc_subsecs(6) > now;
    let row = sqlx::query_as::<_, JobScheduleRow>(sqlx::AssertSqlSafe(sql))
        .bind(payload.name)
        .bind(payload.job_type.as_str())
        .bind(payload.organization_id)
        .bind(payload.payload_template)
        .bind(payload.cron_expr)
        .bind(payload.is_active)
        .bind(payload.next_fire_at)
        .bind(payload.max_jitter_seconds)
        .bind(cursor_after_cron_change(
            payload,
            now,
            requested_future_start,
        ))
        .bind(now)
        .bind(requested_future_start)
        .fetch_one(&mut **tx)
        .await
        .map_err(|error| Error::from_query_sqlx_with_context(error_context, error))?;

    job_schedule_from_row(row)
}

// Callers pass the current time as the initial cursor on every start; applying it to a stored
// schedule would fire it off its cron on each change, and on each flip between versions.
// The upsert keeps the cursor of an active schedule that remains active and is already due,
// unless the caller asks for a later start.
fn cursor_after_cron_change(
    payload: &JobScheduleUpsert<'_>,
    now: DateTime<Utc>,
    requested_future_start: bool,
) -> DateTime<Utc> {
    if requested_future_start {
        return payload.next_fire_at;
    }
    next_cron_occurrence(payload.cron_expr, now).unwrap_or(payload.next_fire_at)
}
