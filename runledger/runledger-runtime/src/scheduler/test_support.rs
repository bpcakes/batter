use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::PgPool;
use sqlx::types::Uuid;

use super::materialize_due_schedules_tx;

pub(super) fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("fixed timestamp")
        .with_timezone(&Utc)
}

pub(super) async fn insert_schedule(
    pool: &PgPool,
    name: &str,
    job_type: &str,
    kind: &str,
    cron: &str,
    next_fire_at: DateTime<Utc>,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO job_schedules (name, job_type, organization_id, payload_template, cron_expr, next_fire_at)
         VALUES ($1, $2, NULL, $3::jsonb, $4, $5)
         RETURNING id",
    )
    .bind(name)
    .bind(job_type)
    .bind(json!({"kind":kind}))
    .bind(cron)
    .bind(next_fire_at)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|error| panic!("insert schedule {name}: {error}"))
}

pub(super) async fn queued_jobs(pool: &PgPool, job_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*)::bigint FROM job_queue WHERE job_type = $1")
        .bind(job_type)
        .fetch_one(pool)
        .await
        .expect("count enqueued jobs")
}

pub(super) async fn queued_payload(pool: &PgPool, job_type: &str) -> serde_json::Value {
    sqlx::query_scalar("SELECT payload FROM job_queue WHERE job_type = $1")
        .bind(job_type)
        .fetch_one(pool)
        .await
        .expect("load enqueued payload")
}

pub(super) async fn next_fire_at(pool: &PgPool, schedule_id: Uuid) -> DateTime<Utc> {
    sqlx::query_scalar("SELECT next_fire_at FROM job_schedules WHERE id = $1")
        .bind(schedule_id)
        .fetch_one(pool)
        .await
        .expect("load next schedule fire time")
}

pub(super) async fn materialize_at(pool: &PgPool, now: DateTime<Utc>) {
    let mut tx = pool.begin().await.expect("begin materialize tx");
    materialize_due_schedules_tx(&mut tx, now, 10)
        .await
        .expect("materialize due schedules");
    tx.commit().await.expect("commit materialize tx");
}
