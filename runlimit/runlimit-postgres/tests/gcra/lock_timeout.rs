use std::{borrow::Cow, error::Error as StdError, time::Duration};

use runlimit_core::{
    Check, ConsumptionStatus, KeyHasher, PolicyId, QuotaPeriod, ScopeId, attempts::AttemptPolicy,
};
use runlimit_postgres::{
    CheckError, CheckPhase, PostgresConfig, PostgresGcraLimiter, attempts::PostgresAttemptLimiter,
};
use sqlx::{PgPool, error::DatabaseError};

use super::{Database, policy, subject};
use crate::support::IsolatedSchema;

const ATTEMPT_LOCK_NAMESPACE: i32 = 0x524c_4154;

fn source_sqlstate(error: &(dyn StdError + 'static)) -> Option<String> {
    let mut current = error.source();
    while let Some(source) = current {
        if let Some(sqlx_error) = source.downcast_ref::<sqlx::Error>() {
            return sqlx_error
                .as_database_error()
                .and_then(DatabaseError::code)
                .map(Cow::into_owned);
        }
        current = source.source();
    }
    None
}

async fn backend_pid(pool: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await
        .expect("query backend pid")
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn gcra_shard_lock_timeout_55p03_is_distinguished_from_57014_and_client_timeout() {
    let mut db = Database::new().await;
    let tested_pool = db.0.additional_pool(1).await;
    let pid_before = backend_pid(&tested_pool).await;

    let policy = policy(1, 1_000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let timeout_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_millis(200))
        .expect("valid operation timeout");
    let limiter = PostgresGcraLimiter::new(tested_pool.clone(), db.limiter_schema())
        .with_config(timeout_config);

    let mut blocker = db.pool.begin().await.expect("begin shard lock blocker");
    sqlx::query("SELECT 1 FROM runlimit_gcra_shards WHERE capacity_shard = 0 FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("hold shard 0 lock");

    let lock_error = limiter
        .check(&check)
        .await
        .expect_err("held shard lock must trigger 55P03");
    assert_eq!(lock_error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(source_sqlstate(&lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    let batch_lock_error = limiter
        .check_all(std::slice::from_ref(&check))
        .await
        .expect_err("held shard lock must trigger 55P03 for batch");
    assert_eq!(
        batch_lock_error.consumption(),
        ConsumptionStatus::NotConsumed
    );
    assert_eq!(source_sqlstate(&batch_lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    blocker.rollback().await.expect("release shard 0 lock");
    assert_eq!(db.row_count().await, 0);

    sqlx::raw_sql(
        "CREATE FUNCTION slow_gcra_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_catalog.pg_sleep(1); RETURN NEW; END $$; \
         CREATE TRIGGER slow_gcra_insert BEFORE INSERT ON runlimit_gcra \
         FOR EACH ROW EXECUTE FUNCTION slow_gcra_insert();",
    )
    .execute(&db.pool)
    .await
    .expect("install slow insert trigger");

    let stmt_error = limiter
        .check(&check)
        .await
        .expect_err("slow insert must trigger 57014");
    assert_eq!(stmt_error.consumption(), ConsumptionStatus::NotConsumed);
    assert!(matches!(
        stmt_error,
        CheckError::TimedOutBeforeCommit {
            phase: CheckPhase::UpdatingCounters
        }
    ));
    assert_eq!(source_sqlstate(&stmt_error), None);
    assert_ne!(source_sqlstate(&lock_error), source_sqlstate(&stmt_error));
    // Reusing the same backend proves PostgreSQL's 57014 fired before Tokio's client timeout.
    assert_eq!(backend_pid(&tested_pool).await, pid_before);
    assert_eq!(db.row_count().await, 0);

    let held_connection = tested_pool.acquire().await.expect("hold the single slot");
    let acquire_timeout = PostgresConfig::new()
        .with_pool_acquire_timeout(Duration::from_millis(50))
        .expect("valid acquire timeout");
    let client_error = PostgresGcraLimiter::new(tested_pool.clone(), db.limiter_schema())
        .with_config(acquire_timeout)
        .check(&check)
        .await
        .expect_err("held pool slot must trigger client-side timeout");
    drop(held_connection);
    assert_eq!(client_error.consumption(), ConsumptionStatus::NotConsumed);
    assert!(matches!(
        client_error,
        CheckError::TimedOutBeforeCommit {
            phase: CheckPhase::AcquiringConnection
        }
    ));
    assert_eq!(source_sqlstate(&client_error), None);
    assert_ne!(source_sqlstate(&lock_error), source_sqlstate(&client_error));

    db.teardown().await;
}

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
        .with_operation_timeout(Duration::from_millis(200))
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
    assert_eq!(lock_error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(source_sqlstate(&lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    blocker
        .rollback()
        .await
        .expect("release attempt shard lock");

    sqlx::raw_sql(
        "CREATE FUNCTION slow_attempt_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_catalog.pg_sleep(1); RETURN NEW; END $$; \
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
    // Reusing the same backend proves PostgreSQL's 57014 fired before Tokio's client timeout.
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM runlimit_attempts")
        .fetch_one(&db.pool)
        .await
        .expect("count attempt rows");
    assert_eq!(rows, 0);

    db.teardown().await;
}
