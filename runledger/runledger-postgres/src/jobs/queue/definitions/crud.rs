use chrono::{DateTime, Utc};
use runledger_core::jobs::JobType;

use super::super::super::errors::validate_pagination;
use super::super::super::row_decode::parse_job_type_name;
use super::super::super::schedule_definition_guard::{
    self, GuardLockContext, ScheduleDefinitionLockError,
};
use super::super::super::types::{
    JobDefinitionListFilter, JobDefinitionRecord, JobDefinitionUpdate, JobDefinitionUpsert,
};
use crate::{DbPool, DbTx, Error, Result};

struct JobDefinitionRow {
    job_type: String,
    version: i32,
    max_attempts: i32,
    default_timeout_seconds: i32,
    default_priority: i32,
    is_enabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl JobDefinitionRow {
    fn into_record(self) -> Result<JobDefinitionRecord> {
        Ok(JobDefinitionRecord {
            job_type: parse_job_type_name(self.job_type)?,
            version: self.version,
            max_attempts: self.max_attempts,
            default_timeout_seconds: self.default_timeout_seconds,
            default_priority: self.default_priority,
            is_enabled: self.is_enabled,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// Creates or updates a job definition inside an existing transaction.
///
/// # Errors
/// Returns an error if PostgreSQL rejects the upsert, or if disabling the
/// definition would leave an active schedule referencing this job type.
pub async fn upsert_job_definition_tx(
    tx: &mut DbTx<'_>,
    payload: &JobDefinitionUpsert<'_>,
) -> Result<()> {
    if !payload.is_enabled {
        prepare_definition_disable_update_guard_tx(tx).await?;
        reject_active_schedule_for_disabled_job_type_update_tx(tx, payload.job_type.as_str())
            .await?;
    }

    write_definition_tx(tx, payload, DefinitionWrite::ApplyEnabled).await
}

pub async fn insert_job_definition_if_missing_tx(
    tx: &mut DbTx<'_>,
    payload: &JobDefinitionUpsert<'_>,
) -> Result<()> {
    write_definition_tx(tx, payload, DefinitionWrite::InsertIfMissing).await
}

pub(super) enum DefinitionWrite {
    ApplyEnabled,
    PreserveEnabled,
    InsertIfMissing,
}

pub(super) async fn write_definition_tx(
    tx: &mut DbTx<'_>,
    payload: &JobDefinitionUpsert<'_>,
    write: DefinitionWrite,
) -> Result<()> {
    macro_rules! insert {
        ($rows:literal $(+ $rest:literal)*) => {
            sqlx::query!(
                "INSERT INTO job_definitions (
            job_type,
            version,
            max_attempts,
            default_timeout_seconds,
            default_priority,
            is_enabled
         )
         " + $rows $(+ $rest)*,
                payload.job_type as _,
                payload.version,
                payload.max_attempts,
                payload.default_timeout_seconds,
                payload.default_priority,
                payload.is_enabled,
            )
        };
    }

    // DO UPDATE locks the conflicting row even when its own WHERE rejects the change, and
    // that lock blocks enqueues, so an identical row must not reach the conflict clause.
    // Keep the conflict WHERE so concurrent writers passing NOT EXISTS do not overwrite a
    // matching committed row with an earlier transaction-start updated_at.
    macro_rules! upsert {
        ($enabled:literal $(, $same_enabled:literal, $distinct_enabled:literal)?) => {
            insert!(
                "SELECT $1, $2, $3, $4, $5, $6
         WHERE NOT EXISTS (
            SELECT 1
            FROM job_definitions
            WHERE job_type = $1
              AND version = $2
              AND max_attempts = $3
              AND default_timeout_seconds = $4
              AND default_priority = $5"
                $(+ $same_enabled)? + "
         )
         ON CONFLICT (job_type)
         DO UPDATE
            SET version = EXCLUDED.version,
                max_attempts = EXCLUDED.max_attempts,
                default_timeout_seconds = EXCLUDED.default_timeout_seconds,
                default_priority = EXCLUDED.default_priority,
                is_enabled = " + $enabled + ",
                updated_at = now()
          WHERE job_definitions.version IS DISTINCT FROM EXCLUDED.version
             OR job_definitions.max_attempts IS DISTINCT FROM EXCLUDED.max_attempts
             OR job_definitions.default_timeout_seconds IS DISTINCT FROM EXCLUDED.default_timeout_seconds
             OR job_definitions.default_priority IS DISTINCT FROM EXCLUDED.default_priority"
                $(+ $distinct_enabled)?
            )
        };
    }

    let (query, context) = match write {
        DefinitionWrite::ApplyEnabled => (
            upsert!(
                "EXCLUDED.is_enabled",
                "\n              AND is_enabled = $6",
                "\n             OR job_definitions.is_enabled IS DISTINCT FROM EXCLUDED.is_enabled"
            ),
            "upsert job definition",
        ),
        DefinitionWrite::PreserveEnabled => (
            upsert!("job_definitions.is_enabled"),
            "upsert job definition preserving enabled",
        ),
        DefinitionWrite::InsertIfMissing => (
            insert!(
                "VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (job_type)
         DO NOTHING"
            ),
            "insert job definition if missing",
        ),
    };

    query
        .execute(&mut **tx)
        .await
        .map_err(|error| Error::from_query_sqlx_with_context(context, error))?;
    Ok(())
}

pub async fn list_job_definitions(
    pool: &DbPool,
    filter: &JobDefinitionListFilter<'_>,
) -> Result<Vec<JobDefinitionRecord>> {
    validate_pagination(filter.limit, filter.offset)?;

    let escaped_job_type = filter.job_type.map(escape_ilike_pattern);

    let rows = sqlx::query_as!(
        JobDefinitionRow,
        "SELECT
            job_type,
            version,
            max_attempts,
            default_timeout_seconds,
            default_priority,
            is_enabled,
            created_at,
            updated_at
         FROM job_definitions
         WHERE ($1::text IS NULL OR job_type ILIKE '%' || $1 || '%')
         ORDER BY job_type ASC
         LIMIT $2
         OFFSET $3",
        escaped_job_type.as_deref(),
        filter.limit,
        filter.offset,
    )
    .fetch_all(pool)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("list job definitions", error))?;

    rows.into_iter()
        .map(JobDefinitionRow::into_record)
        .collect()
}

fn escape_ilike_pattern(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

async fn prepare_definition_disable_update_guard_tx(tx: &mut DbTx<'_>) -> Result<()> {
    schedule_definition_guard::cap_definition_disable_statement_timeout_tx(tx).await?;
    schedule_definition_guard::lock_schedules_then_definitions_tx(
        tx,
        GuardLockContext::DefinitionDisable,
    )
    .await
    .map_err(ScheduleDefinitionLockError::into_error)
}

async fn reject_active_schedule_for_disabled_job_type_update_tx(
    tx: &mut DbTx<'_>,
    job_type: &str,
) -> Result<()> {
    if let Some(reference) =
        schedule_definition_guard::find_active_schedule_for_job_type_tx(tx, job_type).await?
    {
        return Err(
            schedule_definition_guard::active_schedule_for_disabled_definition_error(&reference),
        );
    }

    Ok(())
}

pub async fn get_job_definition_by_type(
    pool: &DbPool,
    job_type: JobType<'_>,
) -> Result<Option<JobDefinitionRecord>> {
    let row = sqlx::query_as!(
        JobDefinitionRow,
        "SELECT
            job_type,
            version,
            max_attempts,
            default_timeout_seconds,
            default_priority,
            is_enabled,
            created_at,
            updated_at
         FROM job_definitions
         WHERE job_type = $1
         LIMIT 1",
        job_type as _,
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("get job definition by type", error))?;

    row.map(JobDefinitionRow::into_record).transpose()
}

/// Updates a job definition, returning `None` if absent. Disabling rejects new enqueues; queued jobs
/// and remaining steps of accepted workflows still run. A later catalog sync restores its attempts,
/// timeout and priority; an additive sync keeps the disabled state, an exact one re-enables it.
///
/// # Errors
/// Fails if disabling the definition leaves an active schedule referencing this job type.
pub async fn update_job_definition(
    pool: &DbPool,
    job_type: JobType<'_>,
    payload: &JobDefinitionUpdate,
) -> Result<Option<JobDefinitionRecord>> {
    let mut tx = pool.begin().await.map_err(|error| {
        Error::from_query_sqlx_with_context("begin job definition update transaction", error)
    })?;

    if payload.is_enabled == Some(false) {
        prepare_definition_disable_update_guard_tx(&mut tx).await?;
        reject_active_schedule_for_disabled_job_type_update_tx(&mut tx, job_type.as_str()).await?;
    }

    let record = apply_job_definition_update_tx(&mut tx, job_type, payload).await?;
    tx.commit().await.map_err(|error| {
        Error::commit_unconfirmed("commit job definition update transaction", error)
    })?;

    Ok(record)
}

async fn apply_job_definition_update_tx(
    tx: &mut DbTx<'_>,
    job_type: JobType<'_>,
    payload: &JobDefinitionUpdate,
) -> Result<Option<JobDefinitionRecord>> {
    let row = sqlx::query_as!(
        JobDefinitionRow,
        "UPDATE job_definitions
         SET max_attempts = COALESCE($2, max_attempts),
             default_timeout_seconds = COALESCE($3, default_timeout_seconds),
             default_priority = COALESCE($4, default_priority),
             is_enabled = COALESCE($5, is_enabled),
             updated_at = now()
         WHERE job_type = $1
         RETURNING
            job_type,
            version,
            max_attempts,
            default_timeout_seconds,
            default_priority,
            is_enabled,
            created_at,
            updated_at",
        job_type as _,
        payload.max_attempts,
        payload.default_timeout_seconds,
        payload.default_priority,
        payload.is_enabled,
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("update job definition", error))?;

    row.map(JobDefinitionRow::into_record).transpose()
}
