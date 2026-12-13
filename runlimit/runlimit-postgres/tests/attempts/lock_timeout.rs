use std::time::Duration;

use runlimit_core::{KeyHasher, PolicyId, QuotaPeriod, ScopeId, attempts::AttemptPolicy};
use runlimit_postgres::{CheckPhase, attempts::PostgresAttemptLimiter};

use crate::support::{IsolatedSchema, timeout::TimeoutProbe};

const ATTEMPT_LOCK_NAMESPACE: i32 = 0x524c_4154;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn attempt_shard_lock_timeout_55p03_is_distinguished_from_57014() {
    let mut db = IsolatedSchema::with_attempts("attempt_lock", 4).await;
    let probe = TimeoutProbe::new(&mut db).await;

    let period = |ms| QuotaPeriod::new(Duration::from_millis(ms)).expect("valid period");
    let attempt_policy = AttemptPolicy::new(
        PolicyId::new("sign-in").expect("valid policy id"),
        ScopeId::new("account").expect("valid scope id"),
        period(100),
        period(1_000),
        period(10_000),
        period(30_000),
    )
    .expect("valid attempt policy");
    let subject = KeyHasher::new([0x33; 32])
        .expect("valid hasher")
        .hash_attempt_for(&attempt_policy, b"contended-user");
    let key = subject.counter_key();
    let shard = i32::from(key.fingerprint().as_bytes()[0] ^ key.subject().as_bytes()[0]);

    let limiter = PostgresAttemptLimiter::new(probe.pool.clone(), db.limiter_schema())
        .with_config(TimeoutProbe::config());

    let mut blocker = db.pool.begin().await.expect("begin shard lock blocker");
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(ATTEMPT_LOCK_NAMESPACE)
        .bind(shard)
        .execute(&mut *blocker)
        .await
        .expect("hold attempt shard advisory lock");

    let lock_error = TimeoutProbe::server_response(limiter.admit(subject))
        .await
        .expect_err("held attempt shard lock must trigger 55P03");
    probe.assert_check_lock(&lock_error).await;

    blocker
        .rollback()
        .await
        .expect("release attempt shard lock");

    sqlx::raw_sql(
        "CREATE FUNCTION slow_attempt_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_catalog.pg_sleep(5); RETURN NEW; END $$; \
         CREATE TRIGGER slow_attempt_insert BEFORE INSERT ON runlimit_attempts \
         FOR EACH ROW EXECUTE FUNCTION slow_attempt_insert();",
    )
    .execute(&db.pool)
    .await
    .expect("install slow attempt insert trigger");

    let stmt_error = TimeoutProbe::server_response(limiter.admit(subject))
        .await
        .expect_err("slow attempt insert must trigger 57014");
    probe
        .assert_check_statement(&stmt_error, CheckPhase::AcquiringCounterRowLocks)
        .await;

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM runlimit_attempts")
        .fetch_one(&db.pool)
        .await
        .expect("count attempt rows");
    assert_eq!(rows, 0);

    db.teardown().await;
}
