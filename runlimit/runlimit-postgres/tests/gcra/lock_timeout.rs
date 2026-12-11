use std::time::Duration;

use runlimit_core::{Check, ConsumptionStatus};
use runlimit_postgres::{
    BatchCheckError, CheckError, CheckPhase, PostgresConfig, PostgresGcraLimiter,
};

use super::{Database, policy, subject};
use crate::support::{backend_pid, source_sqlstate};

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn gcra_shard_lock_timeout_55p03_is_distinguished_from_57014_and_client_timeout() {
    let mut db = Database::new().await;
    let tested_pool = db.0.additional_pool(1).await;
    let pid_before = backend_pid(&tested_pool).await;

    let policy = policy(1, 1_000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let timeout_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(1))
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
    assert!(matches!(lock_error, CheckError::DefinitelyNotConsumed(_)));
    assert_eq!(lock_error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(source_sqlstate(&lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    let batch_lock_error = limiter
        .check_all(std::slice::from_ref(&check))
        .await
        .expect_err("held shard lock must trigger 55P03 for batch");
    assert!(matches!(
        batch_lock_error,
        BatchCheckError::Check(CheckError::DefinitelyNotConsumed(_))
    ));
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
         BEGIN PERFORM pg_catalog.pg_sleep(5); RETURN NEW; END $$; \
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
    // Server-side 57014 keeps the connection reusable; Tokio's client timeout closes it.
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
