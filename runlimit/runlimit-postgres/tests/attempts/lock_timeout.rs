use std::time::Duration;

use runlimit_core::{
    ConsumptionStatus, KeyHasher, PolicyId, QuotaPeriod, ScopeId, attempts::AttemptPolicy,
};
use runlimit_postgres::{CheckError, PostgresConfig, attempts::PostgresAttemptLimiter};

use crate::support::{IsolatedSchema, backend_pid, source_sqlstate};

const ATTEMPT_LOCK_NAMESPACE: i32 = 0x524c_4154;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn attempt_shard_lock_timeout_55p03_is_distinguished_from_57014() {
    let mut db = IsolatedSchema::create("attempt_lock", 4).await;
    PostgresAttemptLimiter::new(db.pool.clone(), db.limiter_schema())
        .migrate()
        .await
        .expect("migrate attempts schema");
    let tested_pool = db.additional_pool(1).await;
    let pid_before = backend_pid(&tested_pool).await;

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

    let timeout_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(1))
        .expect("valid operation timeout");
    let limiter = PostgresAttemptLimiter::new(tested_pool.clone(), db.limiter_schema())
        .with_config(timeout_config);

    let mut blocker = db.pool.begin().await.expect("begin shard lock blocker");
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(ATTEMPT_LOCK_NAMESPACE)
        .bind(shard)
        .execute(&mut *blocker)
        .await
        .expect("hold attempt shard advisory lock");

    let lock_error = limiter
        .admit(subject)
        .await
        .expect_err("held attempt shard lock must trigger 55P03");
    assert!(matches!(lock_error, CheckError::DefinitelyNotConsumed(_)));
    assert_eq!(lock_error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(source_sqlstate(&lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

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

    let stmt_error = limiter
        .admit(subject)
        .await
        .expect_err("slow attempt insert must trigger 57014");
    assert_eq!(stmt_error.consumption(), ConsumptionStatus::NotConsumed);
    assert!(matches!(
        stmt_error,
        CheckError::TimedOutBeforeCommit { .. }
    ));
    assert_eq!(source_sqlstate(&stmt_error), None);
    assert_ne!(source_sqlstate(&lock_error), source_sqlstate(&stmt_error));
    // Server-side 57014 keeps the connection reusable; Tokio's client timeout closes it.
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM runlimit_attempts")
        .fetch_one(&db.pool)
        .await
        .expect("count attempt rows");
    assert_eq!(rows, 0);

    db.teardown().await;
}
