use std::time::Duration;

use runlimit_core::Check;
use runlimit_postgres::{CheckPhase, PostgresConfig, PostgresGcraLimiter};

use super::{Database, policy, subject};
use crate::support::timeout::{TimeoutProbe, assert_timeout_phase};

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn gcra_shard_lock_timeout_55p03_is_distinguished_from_57014_and_client_timeout() {
    let mut db = Database::new().await;
    let probe = TimeoutProbe::new(&mut db.0).await;

    let policy = policy(1, 1_000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let limiter = PostgresGcraLimiter::new(probe.pool.clone(), db.limiter_schema())
        .with_config(TimeoutProbe::config());

    let mut blocker = db.pool.begin().await.expect("begin shard lock blocker");
    sqlx::query("SELECT 1 FROM runlimit_gcra_shards WHERE capacity_shard = 0 FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("hold shard 0 lock");

    probe.assert_quota_locks(&limiter, &check).await;

    blocker.rollback().await.expect("release shard 0 lock");
    assert_eq!(db.row_count().await, 0);

    sqlx::raw_sql(
        "CREATE FUNCTION slow_gcra_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_catalog.pg_sleep(5); RETURN NEW; END $$; \
         CREATE TRIGGER slow_gcra_insert BEFORE INSERT ON runlimit_gcra \
         FOR EACH ROW EXECUTE FUNCTION slow_gcra_insert();",
    )
    .execute(&db.pool)
    .await
    .expect("install slow insert trigger");

    let stmt_error = TimeoutProbe::server_response(limiter.check(&check))
        .await
        .expect_err("slow insert must trigger 57014");
    probe
        .assert_check_statement(&stmt_error, CheckPhase::UpdatingCounters)
        .await;
    assert_eq!(db.row_count().await, 0);

    let held_connection = probe.pool.acquire().await.expect("hold the single slot");
    let acquire_timeout = PostgresConfig::new()
        .with_pool_acquire_timeout(Duration::from_millis(50))
        .expect("valid acquire timeout");
    let client_error = PostgresGcraLimiter::new(probe.pool.clone(), db.limiter_schema())
        .with_config(acquire_timeout)
        .check(&check)
        .await
        .expect_err("held pool slot must trigger client-side timeout");
    drop(held_connection);
    assert_timeout_phase(&client_error, CheckPhase::AcquiringConnection);

    db.teardown().await;
}
