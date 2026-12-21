use chrono::{DateTime, Utc};
use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, Result};

use super::super::transaction_settings::{PostgresTimeout, cap_local_statement_timeout_tx};
use super::super::types::JobScheduleRecord;
use super::locking::lock_job_schedules_for_due_schedule_claim_tx;
use super::row::{JobScheduleRow, job_schedule_from_row};

/// Claims due active schedules (`next_fire_at <= now`) via `FOR UPDATE SKIP LOCKED`.
/// Acquires `ROW EXCLUSIVE` before row locks to coordinate with exact schedule sync; fails
/// if the query or [`JobScheduleRecord`] decoding fails.
pub async fn claim_due_schedules_tx(
    tx: &mut DbTx<'_>,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<JobScheduleRecord>> {
    lock_job_schedules_for_due_schedule_claim_tx(tx).await?;

    let rows = sqlx::query!(
        "SELECT
            id,
            name,
            job_type,
            organization_id,
            payload_template,
            cron_expr,
            max_jitter_seconds,
            next_fire_at
         FROM job_schedules
         WHERE is_active = true
           AND next_fire_at <= $1
         ORDER BY next_fire_at ASC
         FOR UPDATE SKIP LOCKED
         LIMIT $2",
        now,
        limit,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim due schedules", error))?;

    rows.into_iter()
        .map(|row| {
            job_schedule_from_row(JobScheduleRow {
                id: row.id,
                name: row.name,
                job_type: row.job_type,
                organization_id: row.organization_id,
                payload_template: row.payload_template,
                cron_expr: row.cron_expr,
                is_active: true,
                max_jitter_seconds: row.max_jitter_seconds,
                next_fire_at: row.next_fire_at,
            })
        })
        .collect::<Result<Vec<_>>>()
}

/// Updates `last_fired_at` and `next_fire_at` for a claimed [`JobScheduleRecord::id`]
/// from [`claim_due_schedules_tx`]. Returns `Ok(false)` if the schedule row is missing.
pub async fn mark_schedule_fired_tx(
    tx: &mut DbTx<'_>,
    schedule_id: Uuid,
    fired_at: DateTime<Utc>,
    next_fire_at: DateTime<Utc>,
) -> Result<bool> {
    let result = sqlx::query!(
        "UPDATE job_schedules
         SET last_fired_at = $2,
             next_fire_at = $3,
             updated_at = now()
         WHERE id = $1",
        schedule_id,
        fired_at,
        next_fire_at,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("mark schedule fired", error))?;

    Ok(result.rows_affected() > 0)
}

/// Returns an unlocked hint for the earliest active `next_fire_at`, or `None` if none.
/// Executes inside a rolled-back transaction capped to a 1s `statement_timeout`.
///
/// ```no_run
/// # async fn example(pool: &runledger_postgres::DbPool) -> runledger_postgres::Result<()> {
/// use runledger_postgres::jobs::earliest_active_schedule_fire_at;
///
/// let poll_interval = std::time::Duration::from_secs(30);
/// let wait = match earliest_active_schedule_fire_at(pool).await? {
///     Some(fire_at) => (fire_at - chrono::Utc::now())
///         .to_std()
///         .unwrap_or_default()
///         .min(poll_interval),
///     None => poll_interval,
/// };
/// tokio::time::sleep(wait).await;
/// # Ok(()) }
/// ```
pub async fn earliest_active_schedule_fire_at(pool: &DbPool) -> Result<Option<DateTime<Utc>>> {
    let mut tx = pool.begin().await.map_err(|error| {
        Error::from_query_sqlx_with_context("begin earliest schedule fire read", error)
    })?;
    let read = async {
        cap_local_statement_timeout_tx(
            &mut tx,
            PostgresTimeout::from_secs(1),
            "cap earliest schedule fire read",
        )
        .await?;
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT min(next_fire_at)
             FROM job_schedules
             WHERE is_active",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("read earliest active schedule fire", error)
        })
    }
    .await;
    match (read, tx.rollback().await) {
        (result, Ok(())) => result,
        (Err(operation), Err(rollback)) => {
            Err(Error::RollbackFailure(Box::new(crate::RollbackFailure {
                operation,
                rollback,
            })))
        }
        (Ok(_), Err(error)) => Err(Error::from_query_sqlx_with_context(
            "rollback earliest schedule fire read",
            error,
        )),
    }
}
