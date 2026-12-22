use crate::{DbTx, Error, Result};

use super::super::schedule_definition_guard::{self, GuardLockContext};
use super::super::types::{
    JobScheduleCatalogSyncEntry, JobScheduleCatalogSyncReport, JobScheduleRecord, JobScheduleUpsert,
};
use super::persistence::{ScheduleActiveStatePolicy, persist_job_schedule_tx};
use super::validation::validate_job_schedule_upsert;

/// Upserts catalog-owned schedules one by one inside an existing transaction, preserving
/// `organization_id` and unchanged cron cursors. Unlike [`crate::jobs::upsert_job_schedule_tx`],
/// applies `is_active` on conflict; if the job definition is disabled, stores and reports the
/// schedule as inactive.
pub async fn sync_catalog_job_schedules_tx(
    tx: &mut DbTx<'_>,
    entries: &[JobScheduleCatalogSyncEntry<'_>],
) -> Result<JobScheduleCatalogSyncReport> {
    let mut synced_schedule_names = Vec::with_capacity(entries.len());
    let mut disabled_definition_schedule_names = Vec::new();
    for entry in entries {
        let schedule = upsert_catalog_job_schedule_tx(tx, &entry.upsert).await?;
        if entry.upsert.is_active && !schedule.is_active {
            disabled_definition_schedule_names.push(schedule.name.clone());
        }
        synced_schedule_names.push(schedule.name);
    }

    Ok(JobScheduleCatalogSyncReport {
        synced_schedule_names,
        disabled_definition_schedule_names,
    })
}

async fn upsert_catalog_job_schedule_tx(
    tx: &mut DbTx<'_>,
    payload: &JobScheduleUpsert<'_>,
) -> Result<JobScheduleRecord> {
    validate_job_schedule_upsert(payload)?;

    let mut payload = payload.clone();
    if payload.is_active {
        schedule_definition_guard::lock_schedules_then_definitions_tx(
            tx,
            GuardLockContext::ActiveScheduleWrite,
        )
        .await
        .map_err(schedule_definition_guard::ScheduleDefinitionLockError::into_error)?;
        payload.is_active = schedule_definition_guard::existing_job_definition_is_enabled_tx(
            tx,
            payload.job_type.as_str(),
        )
        .await?;
    }

    persist_job_schedule_tx(
        tx,
        &payload,
        ScheduleActiveStatePolicy::ApplyRequested,
        "sync catalog job schedule",
    )
    .await
}

/// Deactivates enabled schedules in `scope_names` that are absent from `present_names`.
/// Schedules outside `scope_names` are left untouched.
pub async fn deactivate_schedules_absent_from_names_tx(
    tx: &mut DbTx<'_>,
    scope_names: &[String],
    present_names: &[String],
) -> Result<Vec<String>> {
    if scope_names.is_empty() {
        return Ok(Vec::new());
    }

    let mut rows = sqlx::query_scalar::<_, String>(
        "UPDATE job_schedules
         SET is_active = false,
             updated_at = now()
         WHERE is_active = true
           AND name = ANY($1::text[])
           AND name <> ALL($2::text[])
         RETURNING name",
    )
    .bind(scope_names)
    .bind(present_names)
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("deactivate absent catalog schedules", error)
    })?;

    rows.sort();
    Ok(rows)
}
