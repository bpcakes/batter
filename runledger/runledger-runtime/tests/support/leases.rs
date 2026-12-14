use sqlx::PgPool;
use uuid::Uuid;

pub(super) async fn expire_job_lease(pool: &PgPool, job_id: Uuid) {
    expire_job_leases(pool, &[job_id]).await;
}

pub(super) async fn expire_job_leases(pool: &PgPool, job_ids: &[Uuid]) {
    let update = sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = now() - interval '10 seconds'
         WHERE id = ANY($1)",
    )
    .bind(job_ids)
    .execute(pool)
    .await
    .expect("expire leased jobs");
    assert_eq!(update.rows_affected(), job_ids.len() as u64);
}
