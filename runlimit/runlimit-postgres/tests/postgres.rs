//! Opt-in integration tests against a real `PostgreSQL` database.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests provision and inspect database state with their own SQL"
)]
use std::{
    future::{Future, poll_fn},
    process,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use runlimit_core::{
    AdmissionOutcome, BatchDecision, BatchDecisionView, Check, CleanupOutcome, ConsumptionStatus,
    Decision, DecisionView, Denial, FixedWindowPolicy, Limiter, MAX_LIMIT, MAX_WINDOW,
    MAX_WINDOW_MILLIS, PolicyId, QuotaMode, ScopeId, SubjectKey,
};
use runlimit_postgres::{
    BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL, CREATE_RUNLIMIT_FIXED_WINDOWS_SQL, CheckError,
    HARD_MAX_ROWS_PER_SHARD, MIGRATOR, MaintenanceError, PostgresConfig, PostgresLimiter,
    SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL,
};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool, migrate::Migrate, postgres::PgPoolOptions};
use support::{
    IsolatedSchema, admin_pool, capacity_shard_for,
    decisions::key,
    key_in_capacity_shard,
    observer::{Event, RecordingObserver},
};
use tokio::{sync::Barrier, time::sleep};

const CLEANUP_SQL: &str = include_str!("../src/cleanup_expired_by_key.sql");
#[path = "postgres/capacity.rs"]
mod capacity;
#[path = "postgres/cleanup.rs"]
mod cleanup;
#[path = "postgres/concurrency.rs"]
mod concurrency;
#[path = "postgres/conformance.rs"]
mod conformance;
#[path = "postgres/migrations.rs"]
mod migrations;

#[path = "postgres/cleanup_plan.rs"]
mod cleanup_plan;
#[path = "postgres/lock_timeout.rs"]
mod lock_timeout;
mod support;

static NEXT_POLICY: AtomicU64 = AtomicU64::new(0);

fn storage_capacity() -> Denial {
    Denial::StorageCapacity { retry_after: None }
}

fn available(decision: &Decision) -> u64 {
    match decision.view() {
        DecisionView::Allowed { allowance } => allowance.available(),
        DecisionView::Denied { .. } | DecisionView::ShadowDenied { .. } => {
            panic!("expected an allowed decision, got {decision:?}")
        }
    }
}

async fn test_pool(maximum_connections: u32) -> PgPool {
    let pool = admin_pool(maximum_connections).await;
    PostgresLimiter::new(pool.clone(), support::default_schema())
        .migrate()
        .await
        .expect("apply Runlimit migrations");
    pool
}

async fn isolated_fixed_window(maximum_connections: u32) -> IsolatedSchema {
    let admin_pool = test_pool(1).await;
    let fixture =
        IsolatedSchema::create_with_admin(admin_pool, "cleanup", maximum_connections).await;
    sqlx::raw_sql(CREATE_RUNLIMIT_FIXED_WINDOWS_SQL)
        .execute(&fixture.pool)
        .await
        .expect("create isolated cleanup-test table");
    sqlx::raw_sql(BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL)
        .execute(&fixture.pool)
        .await
        .expect("install isolated cardinality ledger");
    fixture
}

fn unique_policy(label: &str, limit: u64, window: Duration) -> FixedWindowPolicy {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_nanos();
    let sequence = NEXT_POLICY.fetch_add(1, Ordering::Relaxed);
    FixedWindowPolicy::new(
        PolicyId::new(format!(
            "test.{label}.{}.{}.{}",
            process::id(),
            timestamp,
            sequence
        ))
        .expect("generated policy identifier is valid"),
        ScopeId::new("subject").expect("static scope identifier is valid"),
        limit,
        window,
    )
    .expect("generated fixed-window policy is valid")
}

fn test_limiter(pool: PgPool) -> PostgresLimiter {
    PostgresLimiter::new(pool, support::default_schema()).with_config(test_config())
}

fn test_config() -> PostgresConfig {
    PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(10))
        .expect("test timeout is valid")
}

async fn capacity_row_count(pool: &PgPool, capacity_shard: i16) -> i64 {
    sqlx::query_scalar(
        r"
SELECT row_count
FROM runlimit_capacity_shards
WHERE capacity_shard = $1
",
    )
    .bind(capacity_shard)
    .fetch_one(pool)
    .await
    .expect("read capacity ledger row")
}

async fn delete_counter(pool: &PgPool, policy: &FixedWindowPolicy, subject: SubjectKey) -> u64 {
    sqlx::query(
        r"
DELETE FROM runlimit_fixed_windows
WHERE
    config_fingerprint = $1
    AND subject_key = $2
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("delete test counter")
    .rows_affected()
}

async fn stored_counter_usage(
    pool: &PgPool,
    policy: &FixedWindowPolicy,
    subject: SubjectKey,
) -> i64 {
    sqlx::query_scalar(
        r"
SELECT used
FROM runlimit_fixed_windows
WHERE
    config_fingerprint = $1
    AND subject_key = $2
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .fetch_one(pool)
    .await
    .expect("read test counter usage")
}

async fn lock_counter(
    pool: &PgPool,
    policy: &FixedWindowPolicy,
    subject: SubjectKey,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut blocker = pool.begin().await.expect("begin blocker transaction");
    sqlx::query(
        r"
SELECT 1
FROM runlimit_fixed_windows
WHERE
    config_fingerprint = $1
    AND subject_key = $2
FOR UPDATE
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .fetch_one(&mut *blocker)
    .await
    .expect("lock existing counter row");
    blocker
}

async fn insert_counter_window(
    pool: &PgPool,
    policy: &FixedWindowPolicy,
    subject: SubjectKey,
    starts_after_seconds: i64,
    expires_after_seconds: i64,
) {
    sqlx::query(
        r"
INSERT INTO runlimit_fixed_windows (
    policy_id,
    scope_id,
    config_fingerprint,
    subject_key,
    window_started_at,
    window_expires_at,
    used
)
VALUES (
    $1,
    $2,
    $3,
    $4,
    clock_timestamp() + $5::BIGINT * INTERVAL '1 second',
    clock_timestamp() + $6::BIGINT * INTERVAL '1 second',
    1
)
",
    )
    .bind(policy.id().as_str())
    .bind(policy.scope().as_str())
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .bind(starts_after_seconds)
    .bind(expires_after_seconds)
    .execute(pool)
    .await
    .expect("insert counter with a controlled window");
}

async fn counter_exists(pool: &PgPool, policy: &FixedWindowPolicy, subject: SubjectKey) -> bool {
    sqlx::query_scalar(
        r"
SELECT EXISTS (
    SELECT 1
    FROM runlimit_fixed_windows
    WHERE
        config_fingerprint = $1
        AND subject_key = $2
)
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .fetch_one(pool)
    .await
    .expect("check whether the test counter exists")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn single_quota_denial_and_anchored_reset() {
    let pool = test_pool(4).await;
    let limiter = test_limiter(pool.clone());
    let policy = unique_policy("single", 2, Duration::from_secs(60));
    let subject = key(1);
    let check = Check::new(subject.bind(&policy));

    let first = limiter.check(&check).await.expect("first check succeeds");
    assert!(first.permits_request());
    assert_eq!(available(&first), 1);
    assert!(matches!(
        first.view(),
        DecisionView::Allowed { allowance } if !allowance.replenishes_after().duration().is_zero()
    ));

    let second = limiter.check(&check).await.expect("second check succeeds");
    assert!(second.permits_request());
    assert_eq!(available(&second), 0);

    let denied = limiter.check(&check).await.expect("denial is a decision");
    let DecisionView::Denied {
        denial: Denial::QuotaExceeded(quota),
    } = denied.view()
    else {
        panic!("expected a quota denial, got {denied:?}")
    };
    let retry_after = quota.retry_after().duration();
    assert!(!retry_after.is_zero());
    assert!(retry_after <= policy.window().duration());

    // Age both endpoints by the advertised wait without racing the database clock.
    let wait = retry_after + Duration::from_millis(20);
    let shifted = sqlx::query(
        r"
UPDATE runlimit_fixed_windows
SET
    window_started_at = window_started_at - $3::bigint * INTERVAL '1 millisecond',
    window_expires_at = window_expires_at - $3::bigint * INTERVAL '1 millisecond'
WHERE
    config_fingerprint = $1
    AND subject_key = $2
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .bind(i64::try_from(wait.as_millis()).expect("wait fits in milliseconds"))
    .execute(&pool)
    .await
    .expect("age the anchored window");
    assert_eq!(shifted.rows_affected(), 1);
    let reset = limiter
        .check(&check)
        .await
        .expect("check after expiry succeeds");
    assert!(reset.permits_request());
    assert_eq!(available(&reset), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn portable_policy_upper_bounds_are_stored_exactly() {
    let pool = test_pool(1).await;
    let limiter = test_limiter(pool.clone());
    let policy = unique_policy("portable-maximum", MAX_LIMIT, MAX_WINDOW);
    let subject = key(7);
    let check = Check::new(subject.bind(&policy))
        .with_cost(MAX_LIMIT)
        .unwrap();

    let allowed = limiter.check(&check).await.expect("maximum check succeeds");

    let (stored_used, stored_window_millis): (i64, i64) = sqlx::query_as(
        r"
SELECT
    used,
    (EXTRACT(EPOCH FROM (window_expires_at - window_started_at)) * 1000)::BIGINT
FROM runlimit_fixed_windows
WHERE
    config_fingerprint = $1
    AND subject_key = $2
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .fetch_one(&pool)
    .await
    .expect("read maximum counter");

    let denied = limiter
        .check(&check)
        .await
        .expect("maximum quota denial succeeds");

    let deleted_rows = delete_counter(&pool, &policy, subject).await;
    drop(limiter);
    pool.close().await;

    assert!(matches!(
        allowed.view(),
        DecisionView::Allowed { allowance }
            if allowance.capacity().get() == MAX_LIMIT && allowance.available() == 0
    ));
    assert_eq!(stored_used, i64::MAX);
    assert_eq!(
        u64::try_from(stored_window_millis).unwrap(),
        MAX_WINDOW_MILLIS
    );
    assert!(matches!(
        denied.view(),
        DecisionView::Denied {
            denial: Denial::QuotaExceeded(quota),
        } if quota.capacity().get() == MAX_LIMIT
    ));
    assert_eq!(deleted_rows, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn denied_batch_rolls_back_every_counter() {
    let pool = test_pool(4).await;
    let limiter = test_limiter(pool);
    let first_policy = unique_policy("batch-first", 2, Duration::from_secs(5));
    let saturated_policy = unique_policy("batch-saturated", 1, Duration::from_secs(5));
    let first_check = Check::new(key(2).bind(&first_policy));
    let saturated_check = Check::new(key(3).bind(&saturated_policy));

    assert!(
        limiter
            .check(&saturated_check)
            .await
            .expect("initial saturation succeeds")
            .permits_request()
    );

    let batch = limiter
        .check_all(&[first_check, saturated_check])
        .await
        .expect("denied batch is a decision");
    assert!(matches!(
        batch.view(),
        BatchDecisionView::Denied { index: 1, .. }
    ));

    let after_rollback = limiter
        .check(&first_check)
        .await
        .expect("counter remains usable");
    assert_eq!(available(&after_rollback), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn earliest_denial_skips_a_later_failing_statement() {
    let pool = test_pool(4).await;
    let limiter = test_limiter(pool.clone());
    let denied_policy = unique_policy("batch-a-denied", 1, Duration::from_secs(5));
    let failing_policy = unique_policy("batch-z-errors", 10, Duration::from_secs(5));
    let denied_subject = key(8);
    let failing_subject = key(9);
    let denied_check = Check::new(denied_subject.bind(&denied_policy));
    let failing_check = Check::new(failing_subject.bind(&failing_policy));

    let saturated = limiter
        .check(&denied_check)
        .await
        .expect("saturating check succeeds");
    assert!(saturated.permits_request());

    sqlx::query(
        r"
CREATE OR REPLACE FUNCTION runlimit_test_fail_later_batch_check()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.policy_id LIKE 'test.batch-z-errors.%' THEN
        RAISE EXCEPTION 'injected failure for a later batch check';
    END IF;
    RETURN NEW;
END
$$
",
    )
    .execute(&pool)
    .await
    .expect("create scoped failure trigger function");
    sqlx::query(
        r"
DROP TRIGGER IF EXISTS runlimit_test_fail_later_batch_check
ON runlimit_fixed_windows
",
    )
    .execute(&pool)
    .await
    .expect("drop stale scoped failure trigger");
    sqlx::query(
        r"
CREATE TRIGGER runlimit_test_fail_later_batch_check
BEFORE INSERT OR UPDATE ON runlimit_fixed_windows
FOR EACH ROW
EXECUTE FUNCTION runlimit_test_fail_later_batch_check()
",
    )
    .execute(&pool)
    .await
    .expect("create scoped failure trigger");

    let injected_error = limiter.check(&failing_check).await;
    let batch = limiter.check_all(&[denied_check, failing_check]).await;

    sqlx::query(
        r"
DROP TRIGGER runlimit_test_fail_later_batch_check
ON runlimit_fixed_windows
",
    )
    .execute(&pool)
    .await
    .expect("drop scoped failure trigger");
    sqlx::query("DROP FUNCTION runlimit_test_fail_later_batch_check()")
        .execute(&pool)
        .await
        .expect("drop scoped failure trigger function");
    let deleted_rows = delete_counter(&pool, &denied_policy, denied_subject).await;

    assert!(matches!(
        injected_error,
        Err(CheckError::DefinitelyNotConsumed(_))
    ));
    let batch = batch.expect("later failing statement must not replace a known denial");
    assert!(matches!(
        batch.view(),
        BatchDecisionView::Denied { index: 0, .. }
    ));
    assert_eq!(deleted_rows, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn search_path_clock_shadow_cannot_hijack_admission_or_cleanup_time() {
    let mut fixture = isolated_fixed_window(1).await;
    let setup_pool = fixture.admin_pool.clone();
    let table_pool = fixture.pool.clone();
    let schema = fixture.schema.clone();
    let policy = unique_policy("clock-shadow", 1, Duration::from_hours(1));
    let subject = key(10);
    let check = Check::new(subject.bind(&policy));
    let setup_limiter = PostgresLimiter::new(table_pool.clone(), fixture.limiter_schema())
        .with_config(test_config());
    let first = setup_limiter
        .check(&check)
        .await
        .expect("initialize an active window");
    assert!(first.permits_request());

    sqlx::query(AssertSqlSafe(format!(
        r"
CREATE FUNCTION {schema}.clock_timestamp()
RETURNS TIMESTAMPTZ
LANGUAGE sql
IMMUTABLE
AS $function$
    SELECT TIMESTAMPTZ '2100-01-01 00:00:00+00'
$function$
"
    )))
    .execute(&setup_pool)
    .await
    .expect("create malicious clock shadow");

    let shadowed_pool = fixture.additional_pool(2).await;
    let limiter = PostgresLimiter::new(shadowed_pool.clone(), fixture.limiter_schema())
        .with_config(test_config());

    let denied = limiter
        .check(&check)
        .await
        .expect("authoritative clock remains callable");
    let removed = limiter
        .cleanup_expired(10)
        .await
        .expect("cleanup uses authoritative clock");
    let stored_used = stored_counter_usage(&shadowed_pool, &policy, subject).await;

    drop(limiter);
    drop(setup_limiter);
    let deleted_rows = delete_counter(&table_pool, &policy, subject).await;
    fixture.teardown().await;

    assert!(
        !denied.permits_request(),
        "a search_path-resolved future clock would incorrectly renew the active window"
    );
    assert_eq!(
        removed, 0,
        "a search_path-resolved future clock would incorrectly delete the active window"
    );
    assert_eq!(stored_used, 1);
    assert_eq!(deleted_rows, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn unpolled_limiter_futures_consume_no_quota() {
    let pool = test_pool(2).await;
    let observer = Arc::new(RecordingObserver::default());
    let limiter = test_limiter(pool.clone()).with_observer(observer.clone());
    let policy = unique_policy("lazy-limiter", 1, Duration::from_mins(1));
    let subject = key(12);
    let check = Check::new(subject.bind(&policy));
    let checks = [check];

    drop(Limiter::check(&limiter, &check));
    drop(Limiter::check_all(&limiter, &checks));

    assert!(
        !counter_exists(&pool, &policy, subject).await,
        "dropping unpolled futures must not create a counter row"
    );
    assert_eq!(
        observer.take(),
        [],
        "dropping unpolled futures must not emit admission observations"
    );

    let first = Limiter::check(&limiter, &check)
        .await
        .expect("the first polled check succeeds");
    assert_eq!(
        available(&first),
        0,
        "the first polled check consumes the only quota unit, proving the unpolled futures consumed nothing"
    );
    assert_eq!(stored_counter_usage(&pool, &policy, subject).await, 1);

    let batch = Limiter::check_all(&limiter, &checks)
        .await
        .expect("the polled batch is a decision");
    assert!(matches!(
        batch.view(),
        BatchDecisionView::Denied { index: 0, .. }
    ));
    assert_eq!(
        observer.take(),
        [
            Event::Check(AdmissionOutcome::Allowed, ConsumptionStatus::Consumed),
            Event::Batch {
                batch_size: 1,
                has_policy: true,
                outcome: AdmissionOutcome::QuotaDenied,
                consumption: ConsumptionStatus::NotConsumed,
            },
        ]
    );
    assert_eq!(delete_counter(&pool, &policy, subject).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn set_based_batch_preserves_caller_order_and_array_alignment() {
    let pool = test_pool(4).await;
    let limiter = test_limiter(pool.clone());
    let policies = (0_u64..32)
        .map(|index| {
            unique_policy(
                &format!("set-array-{index:02}"),
                50 + index * 3,
                Duration::from_millis(1_000 + index),
            )
        })
        .collect::<Vec<_>>();
    let checks = policies
        .iter()
        .enumerate()
        .rev()
        .map(|(index, policy)| {
            Check::new(key(100 + u8::try_from(index).unwrap()).bind(policy))
                .with_cost(u64::try_from(index % 7 + 1).unwrap())
                .unwrap()
        })
        .collect::<Vec<_>>();

    let result = limiter.check_all(&checks).await;

    let fingerprints = checks
        .iter()
        .map(|check| check.policy().fingerprint().as_bytes().to_vec())
        .collect::<Vec<_>>();
    let subjects = checks
        .iter()
        .map(|check| check.subject().as_bytes().to_vec())
        .collect::<Vec<_>>();
    let stored_usage = sqlx::query_as::<_, (i64, i64, i64)>(
        r"
WITH input AS (
    SELECT *
    FROM unnest($1::BYTEA[], $2::BYTEA[])
        WITH ORDINALITY AS keys(config_fingerprint, subject_key, input_position)
)
SELECT
    input.input_position,
    windows.used,
    (EXTRACT(EPOCH FROM (
        windows.window_expires_at - windows.window_started_at
    )) * 1000)::BIGINT
FROM input
INNER JOIN runlimit_fixed_windows AS windows
    ON windows.config_fingerprint = input.config_fingerprint
    AND windows.subject_key = input.subject_key
ORDER BY input.input_position
",
    )
    .bind(fingerprints)
    .bind(subjects)
    .fetch_all(&pool)
    .await
    .expect("read set-based batch counters in caller order");

    let mut deleted_rows = 0;
    for check in &checks {
        deleted_rows += delete_counter(&pool, check.policy(), check.subject()).await;
    }

    let batch_decision = result.expect("set-based batch succeeds");
    let BatchDecisionView::Allowed { allowances } = batch_decision.view() else {
        panic!("fresh counters must all be allowed: {batch_decision:?}");
    };
    assert_eq!(allowances.len(), checks.len());
    for (allowance, check) in allowances.iter().zip(&checks) {
        assert_eq!(allowance.capacity(), check.policy().limit());
        assert_eq!(
            allowance.available(),
            check.policy().limit().get() - check.cost()
        );
    }

    assert_eq!(stored_usage.len(), checks.len());
    for (caller_index, ((input_position, used, window_millis), check)) in
        stored_usage.iter().zip(&checks).enumerate()
    {
        assert_eq!(usize::try_from(*input_position).unwrap(), caller_index + 1);
        assert_eq!(u64::try_from(*used).unwrap(), check.cost());
        assert_eq!(
            u64::try_from(*window_millis).unwrap(),
            check.policy().window().millis()
        );
    }
    assert_eq!(deleted_rows, u64::try_from(checks.len()).unwrap());
}
