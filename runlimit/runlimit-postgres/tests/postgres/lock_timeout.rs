use std::time::Duration;

use runlimit_core::{Check, ConsumptionStatus, FixedWindowPolicy, PolicyId, ScopeId, SubjectKey};
use runlimit_postgres::{
    BatchCheckError, CheckError, CheckPhase, CleanupPhase, MaintenanceError, PostgresConfig,
    PostgresLimiter,
};

use crate::support::{IsolatedSchema, backend_pid, source_sqlstate};

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn fixed_window_row_lock_timeout_55p03_is_distinguished_from_57014() {
    let mut db = IsolatedSchema::create("fixed_lock", 4).await;
    PostgresLimiter::new(db.pool.clone(), db.limiter_schema())
        .migrate()
        .await
        .expect("migrate fixed-window schema");
    let tested_pool = db.additional_pool(1).await;
    let pid_before = backend_pid(&tested_pool).await;

    let fixed_policy = FixedWindowPolicy::new(
        PolicyId::new("callback").expect("valid policy id"),
        ScopeId::new("client").expect("valid scope id"),
        2,
        Duration::from_secs(60),
    )
    .expect("valid fixed-window policy");
    let subject = SubjectKey::from_digest([0x44; 32]);
    let check = Check::new(subject.bind(&fixed_policy));

    let seeded = PostgresLimiter::new(tested_pool.clone(), db.limiter_schema())
        .check(&check)
        .await
        .expect("seed counter row");
    assert!(seeded.permits_request());

    let timeout_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(1))
        .expect("valid operation timeout");
    let limiter =
        PostgresLimiter::new(tested_pool.clone(), db.limiter_schema()).with_config(timeout_config);

    let mut blocker = db.pool.begin().await.expect("begin row lock blocker");
    sqlx::query(
        "SELECT 1 FROM runlimit_fixed_windows \
         WHERE config_fingerprint = $1 AND subject_key = $2 FOR UPDATE",
    )
    .bind(fixed_policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .fetch_one(&mut *blocker)
    .await
    .expect("hold counter row lock");

    let lock_error = limiter
        .check(&check)
        .await
        .expect_err("held row lock must trigger 55P03");
    assert!(matches!(lock_error, CheckError::DefinitelyNotConsumed(_)));
    assert_eq!(lock_error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(source_sqlstate(&lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    let batch_lock_error = limiter
        .check_all(std::slice::from_ref(&check))
        .await
        .expect_err("held row lock must trigger 55P03 for batch");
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

    blocker.rollback().await.expect("release counter row lock");

    sqlx::raw_sql(
        "CREATE FUNCTION slow_fixed_update() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_catalog.pg_sleep(5); RETURN NEW; END $$; \
         CREATE TRIGGER slow_fixed_update BEFORE UPDATE ON runlimit_fixed_windows \
         FOR EACH ROW EXECUTE FUNCTION slow_fixed_update();",
    )
    .execute(&db.pool)
    .await
    .expect("install slow update trigger");

    let stmt_error = limiter
        .check(&check)
        .await
        .expect_err("slow update must trigger 57014");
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

    let used: i64 = sqlx::query_scalar(
        "SELECT used FROM runlimit_fixed_windows \
         WHERE config_fingerprint = $1 AND subject_key = $2",
    )
    .bind(fixed_policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .fetch_one(&db.pool)
    .await
    .expect("read counter usage");
    assert_eq!(used, 1);

    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn maintenance_lock_timeout_55p03_is_distinguished_from_57014() {
    let mut db = IsolatedSchema::create("maint_lock", 4).await;
    PostgresLimiter::new(db.pool.clone(), db.limiter_schema())
        .migrate()
        .await
        .expect("migrate fixed-window schema");
    let tested_pool = db.additional_pool(1).await;
    let pid_before = backend_pid(&tested_pool).await;

    let fixed_policy = FixedWindowPolicy::new(
        PolicyId::new("cleanup").expect("valid policy id"),
        ScopeId::new("client").expect("valid scope id"),
        1,
        Duration::from_secs(60),
    )
    .expect("valid fixed-window policy");
    let check = Check::new(SubjectKey::from_digest([0x55; 32]).bind(&fixed_policy));
    PostgresLimiter::new(tested_pool.clone(), db.limiter_schema())
        .check(&check)
        .await
        .expect("seed counter row");
    sqlx::query(
        "UPDATE runlimit_fixed_windows \
         SET window_started_at = clock_timestamp() - interval '2 hours', \
             window_expires_at = clock_timestamp() - interval '1 hour'",
    )
    .execute(&db.pool)
    .await
    .expect("expire counter row");

    let timeout_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(1))
        .expect("valid operation timeout");
    let limiter =
        PostgresLimiter::new(tested_pool.clone(), db.limiter_schema()).with_config(timeout_config);

    let mut blocker = db.pool.begin().await.expect("begin table lock blocker");
    sqlx::query("LOCK TABLE runlimit_fixed_windows IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .expect("hold table lock");

    let lock_error = limiter
        .cleanup_expired(1)
        .await
        .expect_err("held table lock must trigger 55P03");
    assert!(matches!(lock_error, MaintenanceError::Database(_)));
    assert!(!lock_error.may_have_removed_rows());
    assert_eq!(source_sqlstate(&lock_error).as_deref(), Some("55P03"));
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    blocker.rollback().await.expect("release table lock");

    sqlx::raw_sql(
        "CREATE FUNCTION slow_fixed_delete() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_catalog.pg_sleep(5); RETURN OLD; END $$; \
         CREATE TRIGGER slow_fixed_delete BEFORE DELETE ON runlimit_fixed_windows \
         FOR EACH ROW EXECUTE FUNCTION slow_fixed_delete();",
    )
    .execute(&db.pool)
    .await
    .expect("install slow delete trigger");

    let stmt_error = limiter
        .cleanup_expired(1)
        .await
        .expect_err("slow delete must trigger 57014");
    assert!(!stmt_error.may_have_removed_rows());
    assert!(matches!(
        stmt_error,
        MaintenanceError::TimedOutBeforeCommit {
            phase: CleanupPhase::DeletingExpiredWindows
        }
    ));
    assert_eq!(source_sqlstate(&stmt_error), None);
    assert_ne!(source_sqlstate(&lock_error), source_sqlstate(&stmt_error));
    // Reusing the same backend proves PostgreSQL's 57014 fired before Tokio's client timeout.
    assert_eq!(backend_pid(&tested_pool).await, pid_before);

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM runlimit_fixed_windows")
        .fetch_one(&db.pool)
        .await
        .expect("count fixed-window rows");
    assert_eq!(rows, 1);

    db.teardown().await;
}
