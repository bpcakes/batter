use super::*;

const ADVISORY_LOCK_DOMAIN: &[u8] = b"runlimit/postgres-advisory-lock/v1\0";
fn advisory_lock_id(check: &Check<'_>) -> i64 {
    let mut digest = Sha256::new();
    digest.update(ADVISORY_LOCK_DOMAIN);
    digest.update(check.counter_key().to_bytes());
    let digest = digest.finalize();
    let mut id_bytes = [0_u8; 8];
    id_bytes.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(id_bytes)
}

async fn lock_key(pool: &PgPool, check: &Check<'_>) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut blocker = pool.begin().await.expect("begin logical-lock blocker");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(advisory_lock_id(check))
        .execute(&mut *blocker)
        .await
        .expect("hold the key's logical lock");
    blocker
}

async fn wait_for_advisory_waiters(pool: &PgPool, query_fragment: &str, minimum: i64) {
    for _ in 0..200 {
        let waiting: i64 = sqlx::query_scalar(
            r"
SELECT count(*)
FROM pg_stat_activity
WHERE
    datname = current_database()
    AND state = 'active'
    AND wait_event_type = 'Lock'
    AND wait_event = 'advisory'
    AND position($1 IN query) > 0
",
        )
        .bind(query_fragment)
        .fetch_one(pool)
        .await
        .expect("inspect advisory-lock waiters");
        if waiting >= minimum {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("did not observe {minimum} advisory-lock waiter(s) running {query_fragment:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn opposite_order_batches_across_pools_do_not_deadlock_or_over_admit() {
    const ROUNDS: u64 = 8;

    let first_pool = test_pool(4).await;
    let database_url = support::database_url();
    let second_pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&database_url)
        .await
        .expect("connect second replica pool");
    let first_limiter = test_limiter(first_pool.clone());
    let second_limiter = test_limiter(second_pool);
    let policy_a = Arc::new(unique_policy(
        "opposite-order-a",
        ROUNDS * 2,
        Duration::from_secs(10),
    ));
    let policy_b = Arc::new(unique_policy(
        "opposite-order-b",
        ROUNDS * 2,
        Duration::from_secs(10),
    ));
    let subject_a = key(140);
    let subject_b = key(141);
    let mut outcomes = Vec::with_capacity(usize::try_from(ROUNDS).unwrap());

    for _ in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(3));

        let first_task_limiter = first_limiter.clone();
        let first_task_barrier = Arc::clone(&barrier);
        let first_task_a = Arc::clone(&policy_a);
        let first_task_b = Arc::clone(&policy_b);
        let first_task = tokio::spawn(async move {
            let checks = [
                Check::new(subject_a.bind(first_task_a.as_ref())),
                Check::new(subject_b.bind(first_task_b.as_ref())),
            ];
            first_task_barrier.wait().await;
            first_task_limiter.check_all(&checks).await
        });

        let second_task_limiter = second_limiter.clone();
        let second_task_barrier = Arc::clone(&barrier);
        let second_task_a = Arc::clone(&policy_a);
        let second_task_b = Arc::clone(&policy_b);
        let second_task = tokio::spawn(async move {
            let checks = [
                Check::new(subject_b.bind(second_task_b.as_ref())),
                Check::new(subject_a.bind(second_task_a.as_ref())),
            ];
            second_task_barrier.wait().await;
            second_task_limiter.check_all(&checks).await
        });

        barrier.wait().await;
        outcomes.push((first_task.await, second_task.await));
    }

    let stored_a = stored_counter_usage(&first_pool, &policy_a, subject_a).await;
    let stored_b = stored_counter_usage(&first_pool, &policy_b, subject_b).await;
    let after_capacity = first_limiter
        .check_all(&[
            Check::new(subject_a.bind(&policy_a)),
            Check::new(subject_b.bind(&policy_b)),
        ])
        .await;

    let deleted_a = delete_counter(&first_pool, &policy_a, subject_a).await;
    let deleted_b = delete_counter(&first_pool, &policy_b, subject_b).await;

    for (first, second) in outcomes {
        for outcome in [first, second] {
            let outcome = outcome
                .expect("contending batch task does not panic")
                .expect("opposite-order batch completes before its deadline");
            let BatchDecisionView::Allowed { allowances } = outcome.view() else {
                panic!("capacity permits every contending batch: {outcome:?}");
            };
            assert_eq!(allowances.len(), 2);
        }
    }
    assert_eq!(u64::try_from(stored_a).unwrap(), ROUNDS * 2);
    assert_eq!(u64::try_from(stored_b).unwrap(), ROUNDS * 2);
    let after_capacity = after_capacity.expect("post-capacity batch is a decision");
    assert!(matches!(
        after_capacity.view(),
        BatchDecisionView::Denied { index: 0, .. }
    ));
    assert_eq!(deleted_a, 1);
    assert_eq!(deleted_b, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn concurrent_pools_never_over_admit() {
    let first_pool = test_pool(24).await;
    let database_url = support::database_url();
    let second_pool = PgPoolOptions::new()
        .max_connections(24)
        .connect(&database_url)
        .await
        .expect("connect second replica pool");
    let first_limiter = test_limiter(first_pool);
    let second_limiter = test_limiter(second_pool);
    let policy = Arc::new(unique_policy("concurrent", 12, Duration::from_secs(10)));
    let barrier = Arc::new(Barrier::new(49));
    let mut tasks = Vec::with_capacity(48);

    for index in 0_usize..48 {
        let limiter = if index.is_multiple_of(2) {
            first_limiter.clone()
        } else {
            second_limiter.clone()
        };
        let policy = Arc::clone(&policy);
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            limiter
                .check(&Check::new(key(4).bind(&policy)))
                .await
                .expect("concurrent check completes")
                .permits_request()
        }));
    }

    barrier.wait().await;
    let mut admitted = 0;
    for task in tasks {
        admitted += usize::from(task.await.expect("check task does not panic"));
    }

    assert_eq!(admitted, 12);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn concurrent_fresh_single_checks_advance_the_waiters_snapshot() {
    let pool = test_pool(6).await;
    let limiter = test_limiter(pool.clone())
        .with_admission_limit(runlimit_postgres::PostgresAdmissionLimit::new(2).unwrap());
    let policy = unique_policy("concurrent-fresh-single", 1, Duration::from_secs(10));
    let subject = key(156);
    let check = Check::new(subject.bind(&policy));
    let blocker = lock_key(&pool, &check).await;

    let (first, second, ()) = tokio::join!(
        biased;
        limiter.check(&check),
        limiter.check(&check),
        async {
            wait_for_advisory_waiters(&pool, "WITH RECURSIVE acquired(position, locked)", 2).await;
            assert!(matches!(limiter.check(&check).await, Err(CheckError::Overloaded)));
            blocker.commit().await.expect("release fresh-key lock");
        }
    );

    let mut allowed = 0;
    let mut denied = 0;
    for result in [first, second] {
        let decision = result.expect("snapshot fallback returns a decision");
        allowed += usize::from(decision.permits_request());
        denied += usize::from(!decision.permits_request());
    }
    let stored = stored_counter_usage(&pool, &policy, subject).await;
    let deleted = delete_counter(&pool, &policy, subject).await;

    assert_eq!(allowed, 1);
    assert_eq!(denied, 1);
    assert_eq!(stored, 1);
    assert_eq!(deleted, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn fresh_single_waiting_behind_a_batch_advances_its_snapshot() {
    let pool = test_pool(8).await;
    let limiter = test_limiter(pool.clone());
    let target_policy = Arc::new(unique_policy(
        "mixed-fresh-target",
        1,
        Duration::from_secs(10),
    ));
    let companion_policy = Arc::new(unique_policy(
        "mixed-fresh-companion",
        1,
        Duration::from_secs(10),
    ));
    let target_subject = key(157);
    let companion_subject = key(158);
    let target_check = Check::new(target_subject.bind(target_policy.as_ref()));
    let blocker = lock_key(&pool, &target_check).await;

    let batch_limiter = limiter.clone();
    let batch_target_policy = Arc::clone(&target_policy);
    let batch_companion_policy = Arc::clone(&companion_policy);
    let batch = tokio::spawn(async move {
        batch_limiter
            .check_all(&[
                Check::new(target_subject.bind(batch_target_policy.as_ref())),
                Check::new(companion_subject.bind(batch_companion_policy.as_ref())),
            ])
            .await
    });
    wait_for_advisory_waiters(&pool, "WITH RECURSIVE acquired(position, locked)", 1).await;

    let single_limiter = limiter.clone();
    let single_policy = Arc::clone(&target_policy);
    let single = tokio::spawn(async move {
        single_limiter
            .check(&Check::new(target_subject.bind(single_policy.as_ref())))
            .await
    });
    wait_for_advisory_waiters(&pool, "WITH RECURSIVE acquired(position, locked)", 2).await;

    blocker.commit().await.expect("release mixed-path lock");

    let batch = batch
        .await
        .expect("fresh-key batch task does not panic")
        .expect("fresh-key batch succeeds");
    let single = single
        .await
        .expect("fresh-key single task does not panic")
        .expect("fresh-key single returns a decision");
    let target_stored = stored_counter_usage(&pool, &target_policy, target_subject).await;
    let companion_stored = stored_counter_usage(&pool, &companion_policy, companion_subject).await;
    let target_deleted = delete_counter(&pool, &target_policy, target_subject).await;
    let companion_deleted = delete_counter(&pool, &companion_policy, companion_subject).await;

    assert!(matches!(
        batch.view(),
        BatchDecisionView::Allowed { allowances } if allowances.len() == 2
    ));
    assert!(!single.permits_request());
    assert_eq!(target_stored, 1);
    assert_eq!(companion_stored, 1);
    assert_eq!(target_deleted, 1);
    assert_eq!(companion_deleted, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn contended_check_samples_time_after_row_lock() {
    let pool = test_pool(6).await;
    let limiter = test_limiter(pool.clone());
    let policy = Arc::new(unique_policy(
        "lock-crosses-expiry",
        1,
        Duration::from_millis(200),
    ));
    let subject = key(5);

    let first = limiter
        .check(&Check::new(subject.bind(&policy)))
        .await
        .expect("first check succeeds");
    assert!(first.permits_request());

    let blocker = lock_counter(&pool, &policy, subject).await;

    sleep(Duration::from_millis(25)).await;
    let waiting_limiter = limiter.clone();
    let waiting_policy = Arc::clone(&policy);
    let waiting = tokio::spawn(async move {
        waiting_limiter
            .check(&Check::new(subject.bind(waiting_policy.as_ref())))
            .await
    });

    sleep(Duration::from_millis(250)).await;
    blocker.commit().await.expect("release counter row");

    let decision = waiting
        .await
        .expect("waiting task does not panic")
        .expect("waiting check succeeds");
    assert!(
        decision.permits_request(),
        "a clock sampled before the row-lock wait would deny against the expired window"
    );
    assert_eq!(available(&decision), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn successive_lock_waits_share_the_remaining_server_deadline() {
    let mut fixture = isolated_fixed_window(1).await;
    let tested_pool = fixture.pool.clone();
    let blockers = fixture.additional_pool(2).await;
    let observer = fixture.additional_pool(1).await;
    let policy = unique_policy("successive-locks", 2, Duration::from_secs(10));
    let subject = key(97);
    let normal = PostgresLimiter::new(tested_pool.clone(), fixture.limiter_schema())
        .with_config(test_config());
    let seeded = normal
        .check(&Check::new(subject.bind(&policy)))
        .await
        .expect("seed row");
    assert!(seeded.permits_request());
    let backend = support::backend_pid(&tested_pool).await;
    let logical = lock_key(&blockers, &Check::new(subject.bind(&policy))).await;
    let row = lock_counter(&blockers, &policy, subject).await;
    let config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(1))
        .unwrap();
    let limiter =
        PostgresLimiter::new(tested_pool.clone(), fixture.limiter_schema()).with_config(config);
    let owned_policy = policy.clone();
    let request = tokio::spawn(async move {
        limiter
            .check(&Check::new(subject.bind(&owned_policy)))
            .await
    });
    wait_for_advisory_waiters(&observer, "WITH RECURSIVE acquired", 1).await;
    sleep(Duration::from_millis(600)).await;
    logical.rollback().await.expect("release logical lock");
    let error = tokio::time::timeout(Duration::from_secs(2), request)
        .await
        .expect("bounded check")
        .expect("request task")
        .expect_err("row remains locked");
    support::timeout::assert_lock_deadline(&error);
    tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND wait_event_type = 'Lock')")
                .bind(backend).fetch_one(&observer).await.expect("observe tested backend");
            if !waiting { break; }
            sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("the server must not keep the expired check waiting on its second lock");
    row.rollback().await.expect("release row lock");
    assert_eq!(
        stored_counter_usage(&tested_pool, &policy, subject).await,
        1
    );
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn row_lock_timeout_releases_single_connection_pool_slot_without_consuming_quota() {
    let blocker_pool = test_pool(1).await;
    let tested_pool = test_pool(1).await;
    let normal_limiter = test_limiter(blocker_pool.clone());
    let policy = unique_policy("lock-timeout", 2, Duration::from_secs(5));
    let subject = key(6);
    let check = Check::new(subject.bind(&policy));

    let first = normal_limiter
        .check(&check)
        .await
        .expect("first check succeeds");
    assert_eq!(available(&first), 1);

    let blocker = lock_counter(&blocker_pool, &policy, subject).await;

    let short_config = PostgresConfig::new()
        .with_operation_timeout(Duration::from_millis(75))
        .expect("short nonzero timeout is valid");
    let short_limiter = PostgresLimiter::new(tested_pool.clone(), support::default_schema())
        .with_config(short_config);
    let error = short_limiter
        .check(&check)
        .await
        .expect_err("row lock must outlive the operation deadline");
    support::timeout::assert_lock_deadline(&error);

    let probe: i32 = tokio::time::timeout(
        Duration::from_millis(500),
        sqlx::query_scalar("SELECT 1").fetch_one(&tested_pool),
    )
    .await
    .expect("timed-out check releases the only tested-pool slot")
    .expect("replacement tested-pool query succeeds");
    assert_eq!(probe, 1);

    let cancellable_limiter = test_limiter(tested_pool.clone());
    let cancelled =
        tokio::time::timeout(Duration::from_millis(75), cancellable_limiter.check(&check)).await;
    assert!(
        cancelled.is_err(),
        "outer deadline must cancel the check before its configured deadline"
    );

    let probe_after_cancellation: i32 = tokio::time::timeout(
        Duration::from_millis(500),
        sqlx::query_scalar("SELECT 1").fetch_one(&tested_pool),
    )
    .await
    .expect("cancelled check releases the only tested-pool slot")
    .expect("tested-pool query after cancellation succeeds");
    assert_eq!(probe_after_cancellation, 1);

    blocker.commit().await.expect("release counter row");
    let after_timeout = normal_limiter
        .check(&check)
        .await
        .expect("counter remains usable");
    assert!(after_timeout.permits_request());
    assert_eq!(available(&after_timeout), 0);

    let deleted_rows = delete_counter(&blocker_pool, &policy, subject).await;
    drop(short_limiter);
    drop(cancellable_limiter);
    drop(normal_limiter);
    tested_pool.close().await;
    blocker_pool.close().await;
    assert_eq!(deleted_rows, 1);
}
