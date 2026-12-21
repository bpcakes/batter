use super::*;
use sqlx::Connection as _;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn configured_capacity_denies_only_new_keys_in_the_full_shard() {
    let fixture = isolated_fixed_window(4).await;
    let pool = fixture.pool.clone();
    let policy = unique_policy("configured-capacity", 10, Duration::from_mins(1));
    let shard = 17;
    let first_subject = key_in_capacity_shard(&policy, shard, 1);
    let second_subject = key_in_capacity_shard(&policy, shard, 2);
    let denied_subject = key_in_capacity_shard(&policy, shard, 3);
    let other_subject = key_in_capacity_shard(&policy, shard + 1, 4);
    let config = test_config()
        .with_maximum_rows_per_shard(2)
        .expect("two rows per shard is valid");
    let observer = Arc::new(RecordingObserver::default());
    let limiter = fixture
        .fixed_window_limiter()
        .with_config(config)
        .with_observer(observer.clone());

    let first = limiter
        .check(&Check::new(first_subject.bind(&policy)))
        .await
        .expect("first key is admitted");
    let second = limiter
        .check(&Check::new(second_subject.bind(&policy)))
        .await
        .expect("second key is admitted");
    let denied = limiter
        .check(&Check::new(denied_subject.bind(&policy)))
        .await
        .expect("capacity exhaustion is a decision");
    let existing = limiter
        .check(&Check::new(first_subject.bind(&policy)))
        .await
        .expect("an existing key remains usable");
    let other = limiter
        .check(&Check::new(other_subject.bind(&policy)))
        .await
        .expect("another shard retains capacity");

    assert!(first.permits_request());
    assert!(second.permits_request());
    assert_eq!(denied, Decision::denied(storage_capacity()));
    assert!(existing.permits_request());
    assert!(other.permits_request());
    let allowed = Event::Check(AdmissionOutcome::Allowed, ConsumptionStatus::Consumed);
    let denied = Event::Check(
        AdmissionOutcome::CapacityDenied,
        ConsumptionStatus::NotConsumed,
    );
    assert_eq!(
        observer.take(),
        [allowed, allowed, denied, allowed, allowed]
    );
    assert_eq!(capacity_row_count(&pool, i16::from(shard)).await, 2);
    assert_eq!(capacity_row_count(&pool, i16::from(shard + 1)).await, 1);

    assert_eq!(delete_counter(&pool, &policy, first_subject).await, 1);
    assert_eq!(delete_counter(&pool, &policy, second_subject).await, 1);
    assert_eq!(delete_counter(&pool, &policy, denied_subject).await, 0);
    assert_eq!(delete_counter(&pool, &policy, other_subject).await, 1);
    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn expired_rows_hold_capacity_until_cleanup_commits() {
    let fixture = isolated_fixed_window(3).await;
    let pool = fixture.pool.clone();
    let policy = unique_policy("expired-capacity", 10, Duration::from_mins(1));
    let shard = 23;
    let expired_subject = key_in_capacity_shard(&policy, shard, 1);
    let replacement_subject = key_in_capacity_shard(&policy, shard, 2);
    insert_counter_window(&pool, &policy, expired_subject, -120, -60).await;
    let config = test_config()
        .with_maximum_rows_per_shard(1)
        .expect("one row per shard is valid");
    let observer = Arc::new(RecordingObserver::default());
    let limiter = fixture
        .fixed_window_limiter()
        .with_config(config)
        .with_observer(observer.clone());

    let full = limiter
        .check(&Check::new(replacement_subject.bind(&policy)))
        .await
        .expect("an expired stored row still occupies capacity");
    assert_eq!(full, Decision::denied(storage_capacity()));
    assert_eq!(capacity_row_count(&pool, i16::from(shard)).await, 1);

    assert_eq!(
        limiter.cleanup_expired(1).await.expect("cleanup succeeds"),
        1
    );
    assert_eq!(
        observer.take(),
        [
            Event::Check(
                AdmissionOutcome::CapacityDenied,
                ConsumptionStatus::NotConsumed
            ),
            Event::Cleanup(1, CleanupOutcome::Confirmed { removed: 1 }),
        ]
    );
    assert_eq!(capacity_row_count(&pool, i16::from(shard)).await, 0);

    let replacement = limiter
        .check(&Check::new(replacement_subject.bind(&policy)))
        .await
        .expect("cleanup releases the shard slot");
    assert!(replacement.permits_request());
    assert_eq!(capacity_row_count(&pool, i16::from(shard)).await, 1);
    assert_eq!(delete_counter(&pool, &policy, replacement_subject).await, 1);

    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn capacity_denied_batch_rolls_back_and_remains_enforced_in_shadow_mode() {
    let fixture = isolated_fixed_window(3).await;
    let pool = fixture.pool.clone();
    let policy = unique_policy("batch-capacity", 10, Duration::from_mins(1))
        .with_quota_mode(QuotaMode::Shadow);
    let shard = 29;
    let first_subject = key_in_capacity_shard(&policy, shard, 1);
    let second_subject = key_in_capacity_shard(&policy, shard, 2);
    let config = test_config()
        .with_maximum_rows_per_shard(1)
        .expect("one row per shard is valid");
    let limiter = fixture.fixed_window_limiter().with_config(config);

    let result = limiter
        .check_all(&[
            Check::new(first_subject.bind(&policy)),
            Check::new(second_subject.bind(&policy)),
        ])
        .await
        .expect("capacity exhaustion is a batch decision");
    assert_eq!(
        result,
        BatchDecision::denied(1, 2, storage_capacity()).unwrap()
    );
    assert_eq!(capacity_row_count(&pool, i16::from(shard)).await, 0);
    assert!(!counter_exists(&pool, &policy, first_subject).await);
    assert!(!counter_exists(&pool, &policy, second_subject).await);

    let admitted = limiter
        .check(&Check::new(first_subject.bind(&policy)))
        .await
        .expect("rolled-back capacity remains available");
    assert!(admitted.permits_request());
    assert_eq!(delete_counter(&pool, &policy, first_subject).await, 1);

    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn shadow_quota_denial_is_reported_without_consuming_more_quota() {
    let fixture = isolated_fixed_window(2).await;
    let pool = fixture.pool.clone();
    let policy =
        unique_policy("shadow-quota", 1, Duration::from_mins(1)).with_quota_mode(QuotaMode::Shadow);
    let earlier_subject = key_in_capacity_shard(&policy, 30, 1);
    let exhausted_subject = key_in_capacity_shard(&policy, 30, 2);
    let limiter = fixture.fixed_window_limiter().with_config(test_config());

    let allowed = limiter
        .check(&Check::new(exhausted_subject.bind(&policy)))
        .await
        .expect("first shadow-policy check is consumed");
    let single_shadow_denial = limiter
        .check(&Check::new(exhausted_subject.bind(&policy)))
        .await
        .expect("single shadow quota exhaustion is a decision");
    assert!(allowed.permits_request());
    assert!(single_shadow_denial.permits_request());
    assert!(matches!(
        single_shadow_denial.view(),
        DecisionView::ShadowDenied { denial } if denial.capacity().get() == 1
    ));
    assert_eq!(
        stored_counter_usage(&pool, &policy, exhausted_subject).await,
        1
    );

    let batch_shadow_denial = limiter
        .check_all(&[
            Check::new(earlier_subject.bind(&policy)),
            Check::new(exhausted_subject.bind(&policy)),
        ])
        .await
        .expect("shadow quota exhaustion is a batch decision");
    assert!(batch_shadow_denial.permits_request());
    assert!(matches!(
        batch_shadow_denial.view(),
        BatchDecisionView::ShadowDenied {
            index: 1,
            batch_size,
            denial,
        } if batch_size.get() == 2 && denial.capacity().get() == 1
    ));
    assert!(!counter_exists(&pool, &policy, earlier_subject).await);
    assert_eq!(
        stored_counter_usage(&pool, &policy, exhausted_subject).await,
        1
    );
    assert_eq!(delete_counter(&pool, &policy, exhausted_subject).await, 1);

    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn database_trigger_hard_cap_blocks_old_writer_insertions() {
    let fixture = isolated_fixed_window(2).await;
    let pool = fixture.pool.clone();
    let policy = unique_policy("trigger-hard-cap", 10, Duration::from_mins(1));
    let shard = 31;
    let subject = key_in_capacity_shard(&policy, shard, 1);
    let mut transaction = pool.begin().await.expect("begin old-writer transaction");
    sqlx::query(
        r"
UPDATE runlimit_capacity_shards
SET row_count = $2
WHERE capacity_shard = $1
",
    )
    .bind(i16::from(shard))
    .bind(i64::from(HARD_MAX_ROWS_PER_SHARD))
    .execute(&mut *transaction)
    .await
    .expect("simulate a shard at the database hard maximum");

    let error = sqlx::query(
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
VALUES ($1, $2, $3, $4, pg_catalog.clock_timestamp(),
        pg_catalog.clock_timestamp() + INTERVAL '1 minute', 1)
",
    )
    .bind(policy.id().as_str())
    .bind(policy.scope().as_str())
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(subject.as_bytes().as_slice())
    .execute(&mut *transaction)
    .await
    .expect_err("the migration trigger rejects an old writer above the hard cap");
    let sqlx::Error::Database(database_error) = error else {
        panic!("hard-cap violation returned a non-database error");
    };
    assert_eq!(database_error.code().as_deref(), Some("23514"));
    assert_eq!(
        database_error.constraint(),
        Some("runlimit_capacity_shards_hard_max")
    );
    transaction
        .rollback()
        .await
        .expect("roll back simulated ledger state");

    assert_eq!(capacity_row_count(&pool, i16::from(shard)).await, 0);
    assert!(!counter_exists(&pool, &policy, subject).await);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn database_trigger_rejects_storage_key_updates_without_ledger_drift() {
    let fixture = isolated_fixed_window(2).await;
    let pool = fixture.pool.clone();
    let policy = unique_policy("immutable-storage-key", 10, Duration::from_mins(1));
    let original_shard = 33;
    let replacement_shard = 34;
    let original_subject = key_in_capacity_shard(&policy, original_shard, 1);
    let replacement_subject = key_in_capacity_shard(&policy, replacement_shard, 2);
    let limiter = fixture.fixed_window_limiter().with_config(test_config());

    let admitted = limiter
        .check(&Check::new(original_subject.bind(&policy)))
        .await
        .expect("create the original counter");
    assert!(admitted.permits_request());
    assert_eq!(
        capacity_row_count(&pool, i16::from(original_shard)).await,
        1
    );
    assert_eq!(
        capacity_row_count(&pool, i16::from(replacement_shard)).await,
        0
    );

    let error = sqlx::query(
        r"
UPDATE runlimit_fixed_windows
SET subject_key = $3
WHERE config_fingerprint = $1 AND subject_key = $2
",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(original_subject.as_bytes().as_slice())
    .bind(replacement_subject.as_bytes().as_slice())
    .execute(&pool)
    .await
    .expect_err("raw storage-key mutation must be rejected");
    let sqlx::Error::Database(database_error) = error else {
        panic!("storage-key mutation returned a non-database error");
    };
    assert_eq!(database_error.code().as_deref(), Some("23514"));
    assert_eq!(
        database_error.constraint(),
        Some("runlimit_fixed_windows_immutable_storage_key")
    );

    assert!(counter_exists(&pool, &policy, original_subject).await);
    assert!(!counter_exists(&pool, &policy, replacement_subject).await);
    assert_eq!(
        capacity_row_count(&pool, i16::from(original_shard)).await,
        1
    );
    assert_eq!(
        capacity_row_count(&pool, i16::from(replacement_shard)).await,
        0
    );
    assert_eq!(delete_counter(&pool, &policy, original_subject).await, 1);
    assert_eq!(
        capacity_row_count(&pool, i16::from(original_shard)).await,
        0
    );

    drop(limiter);
    fixture.teardown().await;
}

struct RollbackCase {
    db: IsolatedSchema,
    limiter: PostgresLimiter,
    policy: FixedWindowPolicy,
    shard: i16,
    subject: SubjectKey,
}

impl RollbackCase {
    async fn new(label: &str, shard: u8, config: PostgresConfig) -> Self {
        let db = isolated_fixed_window(1).await;
        let limiter = db.fixed_window_limiter().with_config(config);
        let policy = unique_policy(label, 10, Duration::from_mins(1));
        let subject = key_in_capacity_shard(&policy, shard, 1);
        Self {
            db,
            limiter,
            policy,
            shard: i16::from(shard),
            subject,
        }
    }

    async fn assert_rolled_back(&self) -> CheckError {
        let error = self
            .limiter
            .check(&Check::new(self.subject.bind(&self.policy)))
            .await
            .expect_err("the injected failure must reject admission");
        assert!(!counter_exists(&self.db.pool, &self.policy, self.subject).await);
        assert_eq!(capacity_row_count(&self.db.pool, self.shard).await, 0);
        error
    }

    async fn remove_trigger(&self, trigger: &'static str, function: &'static str) {
        let schema = &self.db.schema;
        sqlx::query(AssertSqlSafe(format!(
            "DROP TRIGGER {trigger} ON {schema}.runlimit_fixed_windows"
        )))
        .execute(&self.db.admin_pool)
        .await
        .expect("drop test trigger");
        sqlx::query(AssertSqlSafe(format!(
            "DROP FUNCTION {schema}.{function}()"
        )))
        .execute(&self.db.admin_pool)
        .await
        .expect("drop test function");
    }

    async fn assert_recovered(self) {
        let admitted = self
            .limiter
            .check(&Check::new(self.subject.bind(&self.policy)))
            .await
            .expect("the recovered counter admits the first check");
        assert_eq!(available(&admitted), 9);
        assert_eq!(capacity_row_count(&self.db.pool, self.shard).await, 1);
        assert_eq!(
            delete_counter(&self.db.pool, &self.policy, self.subject).await,
            1
        );
        assert_eq!(capacity_row_count(&self.db.pool, self.shard).await, 0);
        drop(self.limiter);
        self.db.teardown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn malformed_upsert_response_is_rejected_before_commit() {
    let case = RollbackCase::new("malformed-response-rollback", 41, test_config()).await;
    let schema = &case.db.schema;
    let corruption_sql = format!(
        r"
CREATE FUNCTION {schema}.corrupt_returned_usage()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $function$
BEGIN
    NEW.used := 11;
    RETURN NEW;
END
$function$;

CREATE TRIGGER corrupt_returned_usage
BEFORE INSERT ON {schema}.runlimit_fixed_windows
FOR EACH ROW
EXECUTE FUNCTION {schema}.corrupt_returned_usage();
"
    );
    sqlx::raw_sql(AssertSqlSafe(corruption_sql))
        .execute(&case.db.admin_pool)
        .await
        .expect("install malformed-response trigger");

    let error = case.assert_rolled_back().await;
    support::assert_semantic_invariant(&error, "stored usage exceeds its policy limit");
    case.remove_trigger("corrupt_returned_usage", "corrupt_returned_usage")
        .await;
    case.assert_recovered().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn undecodable_upsert_field_is_storage_invariant_before_commit() {
    let case = RollbackCase::new("undecodable-response-rollback", 43, test_config()).await;
    let schema = &case.db.schema;
    sqlx::query(AssertSqlSafe(format!(
        "ALTER TABLE {schema}.runlimit_fixed_windows ALTER COLUMN used TYPE NUMERIC"
    )))
    .execute(&case.db.admin_pool)
    .await
    .expect("make returned usage undecodable as an i64");

    let error = case.assert_rolled_back().await;
    support::assert_decode_invariant(&error, "batch update returned undecodable usage");
    sqlx::query(AssertSqlSafe(format!(
        "ALTER TABLE {schema}.runlimit_fixed_windows ALTER COLUMN used TYPE BIGINT USING used::BIGINT"
    )))
    .execute(&case.db.admin_pool)
    .await
    .expect("restore the migration-defined usage type");
    // PostgreSQL cannot reuse the prepared RETURNING plan across a result type change.
    case.db
        .pool
        .acquire()
        .await
        .expect("reacquire the sole session")
        .clear_cached_statements()
        .await
        .expect("clear the temporary numeric result type");

    case.assert_recovered().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn failed_insert_rolls_back_capacity_trigger_accounting() {
    let case = RollbackCase::new(
        "capacity-rollback",
        37,
        test_config()
            .with_maximum_rows_per_shard(1)
            .expect("one row per shard is valid"),
    )
    .await;
    let schema = &case.db.schema;
    let failure_sql = format!(
        r"
CREATE FUNCTION {schema}.fail_after_capacity_accounting()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $function$
BEGIN
    RAISE EXCEPTION 'injected failure after capacity accounting';
END
$function$;

CREATE TRIGGER zz_fail_after_capacity_accounting
AFTER INSERT ON {schema}.runlimit_fixed_windows
FOR EACH STATEMENT
EXECUTE FUNCTION {schema}.fail_after_capacity_accounting();
"
    );
    sqlx::raw_sql(AssertSqlSafe(failure_sql))
        .execute(&case.db.admin_pool)
        .await
        .expect("install post-accounting failure trigger");

    let error = case.assert_rolled_back().await;
    assert!(matches!(error, CheckError::DefinitelyNotConsumed(_)));
    case.remove_trigger(
        "zz_fail_after_capacity_accounting",
        "fail_after_capacity_accounting",
    )
    .await;
    case.assert_recovered().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn concurrent_replicas_never_exceed_configured_shard_capacity() {
    const CAPACITY: u32 = 4;
    const ATTEMPTS: u8 = 24;

    let mut fixture = isolated_fixed_window(12).await;
    let first_pool = fixture.pool.clone();
    let second_pool = fixture.additional_pool(12).await;
    let policy = Arc::new(unique_policy(
        "concurrent-capacity",
        10,
        Duration::from_mins(1),
    ));
    let shard = 41;
    let config = test_config()
        .with_maximum_rows_per_shard(CAPACITY)
        .expect("test shard capacity is valid");
    let first =
        PostgresLimiter::new(first_pool.clone(), fixture.limiter_schema()).with_config(config);
    let second =
        PostgresLimiter::new(second_pool.clone(), fixture.limiter_schema()).with_config(config);
    let barrier = Arc::new(Barrier::new(usize::from(ATTEMPTS) + 1));
    let mut tasks = Vec::with_capacity(usize::from(ATTEMPTS));

    for discriminator in 1..=ATTEMPTS {
        let limiter = if discriminator.is_multiple_of(2) {
            first.clone()
        } else {
            second.clone()
        };
        let policy = Arc::clone(&policy);
        let barrier = Arc::clone(&barrier);
        let subject = key_in_capacity_shard(policy.as_ref(), shard, discriminator);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            (
                subject,
                limiter
                    .check(&Check::new(subject.bind(policy.as_ref())))
                    .await,
            )
        }));
    }
    barrier.wait().await;

    let mut allowed = 0_u32;
    let mut capacity_denied = 0_u32;
    for task in tasks {
        let (_subject, result) = task.await.expect("capacity task does not panic");
        let decision = result.expect("capacity contention returns a decision");
        if decision.permits_request() {
            allowed += 1;
        } else {
            assert_eq!(decision, Decision::denied(storage_capacity()));
            capacity_denied += 1;
        }
    }

    let stored_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM runlimit_fixed_windows")
        .fetch_one(&first_pool)
        .await
        .expect("count concurrent capacity rows");
    assert_eq!(allowed, CAPACITY);
    assert_eq!(capacity_denied, u32::from(ATTEMPTS) - CAPACITY);
    assert_eq!(stored_rows, i64::from(CAPACITY));
    assert_eq!(
        capacity_row_count(&first_pool, i16::from(shard)).await,
        i64::from(CAPACITY)
    );

    assert_eq!(
        sqlx::query("DELETE FROM runlimit_fixed_windows")
            .execute(&first_pool)
            .await
            .expect("delete concurrent capacity rows")
            .rows_affected(),
        u64::from(CAPACITY)
    );
    assert_eq!(capacity_row_count(&first_pool, i16::from(shard)).await, 0);

    drop(first);
    drop(second);
    fixture.teardown().await;
}
