use chrono::{DateTime, Utc};

use crate::jobs::errors::validate_pagination;
use crate::jobs::row_decode::parse_job_type_name;
use crate::jobs::rows::JobEnqueueIntentRecordRow;
use crate::jobs::types::{
    JobEnqueueIntentListFilter, JobEnqueueIntentMetricsFilter, JobEnqueueIntentMetricsRecord,
    JobEnqueueIntentReadListFilter, JobEnqueueIntentReadMetricsFilter, JobEnqueueIntentRecord,
    JobEnqueueIntentStatus, JobReadScope,
};
use crate::{DbPool, Error, Result};

struct JobEnqueueIntentMetricsRow {
    job_type: String,
    pending_count: i64,
    retrying_count: i64,
    max_promotion_attempts: i32,
    conflicted_24h: i64,
    promoted_24h: i64,
    oldest_pending_at: Option<DateTime<Utc>>,
}

/// Lists intents with legacy visibility: no organization filter matches all scopes.
/// Prefer [`list_job_enqueue_intents_with_scope`] for new code.
pub async fn list_job_enqueue_intents(
    pool: &DbPool,
    filter: &JobEnqueueIntentListFilter<'_>,
) -> Result<Vec<JobEnqueueIntentRecord>> {
    list_job_enqueue_intents_with_scope(
        pool,
        &JobEnqueueIntentReadListFilter {
            scope: JobReadScope::from_legacy(filter.organization_id),
            status: filter.status,
            job_type_query: filter.job_type_query,
            limit: filter.limit,
            offset: filter.offset,
        },
    )
    .await
}

pub async fn list_job_enqueue_intents_with_scope(
    pool: &DbPool,
    filter: &JobEnqueueIntentReadListFilter<'_>,
) -> Result<Vec<JobEnqueueIntentRecord>> {
    validate_pagination(filter.limit, filter.offset)?;
    let status = filter.status.map(JobEnqueueIntentStatus::as_db_value);

    let rows = crate::jobs::scoped_read::scoped_list!(
        JobEnqueueIntentRecordRow,
        pool,
        filter.scope,
        "SELECT
            id,
            job_type,
            organization_id,
            payload,
            priority,
            max_attempts,
            timeout_seconds,
            next_run_at,
            idempotency_key,
            stage,
            enqueue_request_version,
            execution_resource_key,
            promotion_attempts,
            next_promotion_at,
            last_attempted_at,
            status,
            promoted_job_id,
            promoted_at,
            conflicted_at,
            last_error_code,
            last_error_message,
            created_at,
            updated_at
         FROM job_enqueue_intents
         WHERE",
        "AND ($2::text IS NULL OR status = $2)
           AND ($3::text IS NULL OR job_type ILIKE '%' || $3 || '%')
         ORDER BY created_at DESC, id DESC
         LIMIT $4
         OFFSET $5",
        status,
        filter.job_type_query,
        filter.limit,
        filter.offset,
    )
    .map_err(|error| Error::from_query_sqlx_with_context("list job enqueue intents", error))?;

    rows.into_iter()
        .map(JobEnqueueIntentRecordRow::into_record)
        .collect()
}

/// Returns pending backlog and rolling 24-hour terminal counts in job-type order.
/// An omitted organization includes all scopes. Prefer [`get_job_enqueue_intent_metrics_with_scope`].
/// Use a limit of 1–1,000 and a nonnegative offset. Types with no current signals are omitted.
pub async fn get_job_enqueue_intent_metrics(
    pool: &DbPool,
    filter: &JobEnqueueIntentMetricsFilter<'_>,
) -> Result<Vec<JobEnqueueIntentMetricsRecord>> {
    get_job_enqueue_intent_metrics_with_scope(
        pool,
        &JobEnqueueIntentReadMetricsFilter {
            scope: JobReadScope::from_legacy(filter.organization_id),
            job_type: filter.job_type,
            limit: filter.limit,
            offset: filter.offset,
        },
    )
    .await
}

pub async fn get_job_enqueue_intent_metrics_with_scope(
    pool: &DbPool,
    filter: &JobEnqueueIntentReadMetricsFilter<'_>,
) -> Result<Vec<JobEnqueueIntentMetricsRecord>> {
    let (is_admin, organization_id) = filter.scope.visibility_predicate();
    validate_pagination(filter.limit, filter.offset)?;
    let job_type = filter.job_type.map(|job_type| job_type.as_str());
    let rows = sqlx::query_as!(
        JobEnqueueIntentMetricsRow,
        "WITH status_metrics AS (
            SELECT
                job_type,
                COUNT(*)::bigint AS pending_count,
                COUNT(*) FILTER (WHERE promotion_attempts > 0)::bigint AS retrying_count,
                MAX(promotion_attempts)::integer AS max_promotion_attempts,
                0::bigint AS conflicted_24h,
                0::bigint AS promoted_24h,
                MIN(created_at) AS oldest_pending_at
            FROM job_enqueue_intents
            WHERE status = 'PENDING'
              AND ($5::boolean OR (organization_id = $1 OR ($1::uuid IS NULL AND organization_id IS NULL)))
              AND ($2::text IS NULL OR job_type = $2)
            GROUP BY job_type

            UNION ALL

            SELECT
                job_type,
                0::bigint AS pending_count,
                0::bigint AS retrying_count,
                0::integer AS max_promotion_attempts,
                COUNT(*)::bigint AS conflicted_24h,
                0::bigint AS promoted_24h,
                NULL::timestamptz AS oldest_pending_at
            FROM job_enqueue_intents
            WHERE status = 'CONFLICTED'
              AND conflicted_at >= now() - interval '24 hours'
              AND ($5::boolean OR (organization_id = $1 OR ($1::uuid IS NULL AND organization_id IS NULL)))
              AND ($2::text IS NULL OR job_type = $2)
            GROUP BY job_type

            UNION ALL

            SELECT
                job_type,
                0::bigint AS pending_count,
                0::bigint AS retrying_count,
                0::integer AS max_promotion_attempts,
                0::bigint AS conflicted_24h,
                COUNT(*)::bigint AS promoted_24h,
                NULL::timestamptz AS oldest_pending_at
            FROM job_enqueue_intents
            WHERE status = 'PROMOTED'
              AND promoted_at >= now() - interval '24 hours'
              AND ($5::boolean OR (organization_id = $1 OR ($1::uuid IS NULL AND organization_id IS NULL)))
              AND ($2::text IS NULL OR job_type = $2)
            GROUP BY job_type
         )
         SELECT
            job_type AS \"job_type!\",
            MAX(pending_count)::bigint AS \"pending_count!\",
            MAX(retrying_count)::bigint AS \"retrying_count!\",
            MAX(max_promotion_attempts)::integer AS \"max_promotion_attempts!\",
            MAX(conflicted_24h)::bigint AS \"conflicted_24h!\",
            MAX(promoted_24h)::bigint AS \"promoted_24h!\",
            MIN(oldest_pending_at) AS oldest_pending_at
         FROM status_metrics
         GROUP BY job_type
         ORDER BY job_type
         LIMIT $3
         OFFSET $4",
        organization_id,
        job_type,
        filter.limit,
        filter.offset,
        is_admin,
    )
    .fetch_all(pool)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("get job enqueue intent metrics", error)
    })?;

    rows.into_iter()
        .map(|row| {
            Ok(JobEnqueueIntentMetricsRecord {
                job_type: parse_job_type_name(row.job_type)?,
                pending_count: row.pending_count,
                retrying_count: row.retrying_count,
                max_promotion_attempts: row.max_promotion_attempts,
                conflicted_24h: row.conflicted_24h,
                promoted_24h: row.promoted_24h,
                oldest_pending_at: row.oldest_pending_at,
            })
        })
        .collect()
}
