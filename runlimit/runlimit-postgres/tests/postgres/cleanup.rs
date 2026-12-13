use super::*;

async fn create_pool_budget_delay_triggers(setup_pool: &PgPool, schema: &str) {
    let trigger_sql = format!(
        r"
CREATE FUNCTION {schema}.sleep_during_admission()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $function$
BEGIN
    PERFORM pg_catalog.pg_sleep(0.1);
    RETURN NEW;
END
$function$;

CREATE TRIGGER sleep_during_admission
BEFORE INSERT ON {schema}.runlimit_fixed_windows
FOR EACH ROW
EXECUTE FUNCTION {schema}.sleep_during_admission();

CREATE FUNCTION {schema}.sleep_during_cleanup()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $function$
BEGIN
    PERFORM pg_catalog.pg_sleep(0.1);
    RETURN OLD;
END
$function$;

CREATE TRIGGER sleep_during_cleanup
BEFORE DELETE ON {schema}.runlimit_fixed_windows
FOR EACH ROW
EXECUTE FUNCTION {schema}.sleep_during_cleanup();
"
    );
    sqlx::raw_sql(AssertSqlSafe(trigger_sql))
        .execute(setup_pool)
        .await
        .expect("create delayed admission and cleanup triggers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn cleanup_uses_an_indexable_cutoff_and_skips_locked_rows() {
    let fixture = isolated_fixed_window(4).await;
    let pool = fixture.pool.clone();
    let limiter = fixture.fixed_window_limiter().with_config(test_config());
    let locked_policy = unique_policy("cleanup-locked-expired", 1, Duration::from_secs(1));
    let expired_policy = unique_policy("cleanup-expired", 1, Duration::from_secs(1));
    let active_policy = unique_policy("cleanup-active", 1, Duration::from_hours(1));
    let locked_subject = key(151);
    let expired_subject = key(152);
    let active_subject = key(153);

    cleanup_plan::assert_indexed_cleanup(&pool).await;

    insert_counter_window(&pool, &locked_policy, locked_subject, -7_200, -3_600).await;
    insert_counter_window(&pool, &expired_policy, expired_subject, -3_600, -1_800).await;
    insert_counter_window(&pool, &active_policy, active_subject, 0, 3_600).await;

    let blocker = lock_counter(&pool, &locked_policy, locked_subject).await;

    let first_cleanup = limiter
        .cleanup_expired(1)
        .await
        .expect("cleanup skips the locked row");
    assert_eq!(first_cleanup, 1);
    assert!(counter_exists(&pool, &locked_policy, locked_subject).await);
    assert!(!counter_exists(&pool, &expired_policy, expired_subject).await);
    assert!(counter_exists(&pool, &active_policy, active_subject).await);

    let active_only = limiter
        .cleanup_expired(1)
        .await
        .expect("cleanup ignores active rows");
    assert_eq!(active_only, 0);

    blocker.commit().await.expect("unlock expired counter");
    let unlocked_cleanup = limiter
        .cleanup_expired(1)
        .await
        .expect("cleanup removes the unlocked expired row");
    assert_eq!(unlocked_cleanup, 1);
    assert!(!counter_exists(&pool, &locked_policy, locked_subject).await);
    assert!(counter_exists(&pool, &active_policy, active_subject).await);

    let deleted_active = delete_counter(&pool, &active_policy, active_subject).await;
    drop(limiter);
    fixture.teardown().await;
    assert_eq!(deleted_active, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn cleanup_timeout_cannot_late_commit_and_releases_pool_slot() {
    let fixture = isolated_fixed_window(1).await;
    let setup_pool = fixture.admin_pool.clone();
    let pool = fixture.pool.clone();
    let schema = fixture.schema.clone();
    let policy = unique_policy("cleanup-timeout", 1, Duration::from_secs(1));
    let subject = key(154);
    insert_counter_window(&pool, &policy, subject, -7_200, -3_600).await;

    let trigger_sql = format!(
        r"
CREATE FUNCTION {schema}.sleep_before_delete()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $function$
BEGIN
    PERFORM pg_catalog.pg_sleep(1);
    RETURN OLD;
END
$function$;

CREATE TRIGGER sleep_before_delete
BEFORE DELETE ON {schema}.runlimit_fixed_windows
FOR EACH ROW
EXECUTE FUNCTION {schema}.sleep_before_delete();
"
    );
    sqlx::raw_sql(AssertSqlSafe(trigger_sql))
        .execute(&setup_pool)
        .await
        .expect("create delayed cleanup trigger");

    let short_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_millis(100))
        .expect("short nonzero timeout is valid");
    let limiter = fixture.fixed_window_limiter().with_config(short_config);
    let error = limiter
        .cleanup_expired(1)
        .await
        .expect_err("delayed cleanup exceeds its operation deadline");
    assert!(matches!(
        error,
        MaintenanceError::TimedOutBeforeCommit { .. }
    ));
    assert!(!error.may_have_removed_rows());

    let probe: i32 = tokio::time::timeout(
        Duration::from_millis(500),
        sqlx::query_scalar("SELECT 1").fetch_one(&pool),
    )
    .await
    .expect("timed-out cleanup releases the only pool slot")
    .expect("replacement pool query succeeds");
    assert_eq!(probe, 1);

    let cancellation_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(5))
        .expect("long cleanup timeout is valid");
    let cancellable_limiter = fixture
        .fixed_window_limiter()
        .with_config(cancellation_config);
    let cancelled = tokio::time::timeout(
        Duration::from_millis(100),
        cancellable_limiter.cleanup_expired(1),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "outer deadline must cancel cleanup before its configured deadline"
    );

    let probe_after_cancellation: i32 = tokio::time::timeout(
        Duration::from_millis(500),
        sqlx::query_scalar("SELECT 1").fetch_one(&pool),
    )
    .await
    .expect("cancelled cleanup releases the only pool slot")
    .expect("pool query after cancellation succeeds");
    assert_eq!(probe_after_cancellation, 1);

    sleep(Duration::from_millis(1_100)).await;
    let row_exists_sql = format!(
        r"
SELECT EXISTS (
    SELECT 1
    FROM {schema}.runlimit_fixed_windows
    WHERE
        config_fingerprint = $1
        AND subject_key = $2
)
"
    );
    let row_exists: bool = sqlx::query_scalar(AssertSqlSafe(row_exists_sql))
        .bind(policy.fingerprint().as_bytes().as_slice())
        .bind(subject.as_bytes().as_slice())
        .fetch_one(&setup_pool)
        .await
        .expect("observe cleanup row through an independent connection");
    assert!(row_exists, "timed-out cleanup must not commit later");

    drop(limiter);
    drop(cancellable_limiter);
    fixture.teardown().await;
}

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn pool_wait_does_not_spend_admission_or_cleanup_operation_budget() {
    let fixture = isolated_fixed_window(1).await;
    let setup_pool = fixture.admin_pool.clone();
    let pool = fixture.pool.clone();
    let schema = fixture.schema.clone();
    let policy = unique_policy("pool-budget-survivor", 1, Duration::from_mins(1));
    let subject = key(155);
    create_pool_budget_delay_triggers(&setup_pool, &schema).await;

    let operation_budget = Duration::from_secs(2);
    let pool_wait = operation_budget + Duration::from_millis(250);
    let config = PostgresConfig::new()
        .with_pool_acquire_timeout(Duration::from_secs(10))
        .expect("ten-second pool budget is valid")
        .with_operation_timeout(operation_budget)
        .expect("two-second operation budget is valid");
    let limiter = fixture.fixed_window_limiter().with_config(config);

    let held_connection = pool
        .acquire()
        .await
        .expect("hold the only pool connection before admission");
    let check = Check::new(subject.bind(&policy));
    let mut admission = Box::pin(limiter.check(&check));
    assert!(
        poll_fn(|cx| Poll::Ready(admission.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    // With the only connection held, no PostgreSQL I/O can race the virtual clock.
    tokio::time::pause();
    tokio::time::advance(pool_wait).await;
    tokio::time::resume();
    drop(held_connection);

    let decision = tokio::time::timeout(Duration::from_secs(10), admission)
        .await
        .expect("admission completes within the watchdog")
        .expect("admission receives a fresh operation budget after pool wait");
    assert!(decision.permits_request());
    assert_eq!(available(&decision), 0);

    sqlx::query(
        r"
UPDATE runlimit_fixed_windows
SET
    window_started_at = pg_catalog.clock_timestamp() - INTERVAL '2 seconds',
    window_expires_at = pg_catalog.clock_timestamp() - INTERVAL '1 second'
WHERE
    config_fingerprint = $1
    AND subject_key = $2
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .execute(&pool)
    .await
    .expect("expire the admitted counter before cleanup");

    let held_connection = pool
        .acquire()
        .await
        .expect("hold the only pool connection before cleanup");
    let mut cleanup = Box::pin(limiter.cleanup_expired(1));
    assert!(
        poll_fn(|cx| Poll::Ready(cleanup.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    tokio::time::pause();
    tokio::time::advance(pool_wait).await;
    tokio::time::resume();
    drop(held_connection);

    let removed = tokio::time::timeout(Duration::from_secs(10), cleanup)
        .await
        .expect("cleanup completes within the watchdog")
        .expect("cleanup receives a fresh operation budget after pool wait");
    assert_eq!(removed, 1);
    assert!(!counter_exists(&pool, &policy, subject).await);

    drop(limiter);
    fixture.teardown().await;
}
