use std::time::Duration;

use runlimit_core::Check;

use super::{Database, policy, subject};

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn admission_runs_as_the_invoker_and_revokes_default_public_execute() {
    let db = Database::new().await;
    let authority: (bool, bool) = sqlx::query_as(
        "SELECT p.prosecdef, EXISTS (
           SELECT FROM pg_catalog.aclexplode(coalesce(p.proacl, pg_catalog.acldefault('f', p.proowner))) a
           WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE'
         ) FROM pg_catalog.pg_proc p WHERE p.oid =
         'runlimit_gcra_admit(bytea[],bytea[],bigint[],bigint[],bigint[],bigint[],bigint)'::regprocedure",
    ).fetch_one(&db.pool).await.unwrap();
    assert_eq!(authority, (false, false));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn batch_uses_the_highest_watermark_and_rounds_fractional_expiry_up() {
    let db = Database::new().await;
    sqlx::query(
        "UPDATE runlimit_gcra_shards SET observed_at_ms = 4102444800000 WHERE capacity_shard = 0",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let policy = policy(3, 1000, 3);
    let checks = [
        Check::new(subject(1, 255, &policy).bind(&policy)),
        Check::new(subject(2, 0, &policy).bind(&policy))
            .with_cost(2)
            .unwrap(),
    ];
    assert!(
        db.limiter()
            .check_all(&checks)
            .await
            .unwrap()
            .permits_request()
    );
    let state: Vec<(i16, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT capacity_shard, row_count, observed_at_ms, tat_scaled::bigint, expires_at_ms
         FROM runlimit_gcra JOIN runlimit_gcra_shards USING (capacity_shard) ORDER BY capacity_shard",
    ).fetch_all(&db.pool).await.unwrap();
    assert_eq!(
        state,
        [
            (
                0,
                1,
                4_102_444_800_000,
                12_307_334_402_000,
                4_102_444_800_667
            ),
            (
                255,
                1,
                4_102_444_800_000,
                12_307_334_401_000,
                4_102_444_800_334
            ),
        ]
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn denial_skips_even_writes_that_a_later_rollback_would_hide() {
    let db = Database::new().await;
    db.freeze_time().await;
    let policy = policy(1, 1000, 1);
    let exhausted = Check::new(subject(2, 1, &policy).bind(&policy));
    let limiter = db.limiter();
    assert!(limiter.check(&exhausted).await.unwrap().permits_request());
    sqlx::raw_sql(
        "CREATE FUNCTION forbid_write() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'write before whole batch passed'; END $$;
         CREATE TRIGGER reject_counter BEFORE INSERT OR UPDATE ON runlimit_gcra
         FOR EACH ROW EXECUTE FUNCTION forbid_write();
         CREATE TRIGGER reject_watermark BEFORE UPDATE ON runlimit_gcra_shards
         FOR EACH ROW EXECUTE FUNCTION forbid_write();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let fresh = Check::new(subject(1, 0, &policy).bind(&policy));
    assert!(matches!(
        limiter.check_all(&[fresh, exhausted]).await.unwrap().view(),
        runlimit_core::BatchDecisionView::Denied { index: 1, .. }
    ));
    db.teardown().await;
}

pub(super) async fn blocked_by(db: &Database, holder: i32) -> i32 {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let blocked = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                 AND wait_event_type = 'Lock' AND query LIKE '%FROM runlimit_gcra_admit(%'
                 AND $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(holder)
            .fetch_optional(&db.admin_pool)
            .await
            .unwrap();
            if let Some(pid) = blocked {
                break pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn reverse_batch_locks_low_first_and_reads_the_counter_committed_during_the_wait() {
    let db = Database::new().await;
    db.freeze_time().await;
    let policy = policy(1, 1000, 1);
    let high = subject(1, 255, &policy);
    let low = subject(2, 0, &policy);
    let mut blocker = db.pool.begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM runlimit_gcra_shards WHERE capacity_shard = 255 FOR UPDATE",
    )
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    let limiter = db.limiter().with_config(crate::support::test_config());
    let checks = [
        Check::new(high.bind(&policy)),
        Check::new(low.bind(&policy)),
    ];
    let pending = limiter.check_all(&checks);
    tokio::pin!(pending);
    tokio::select! {
        _ = blocked_by(&db, holder) => {}
        result = &mut pending => panic!("batch finished without waiting on the high shard: {result:?}"),
    }
    // KEY SHARE conflicts only with FOR UPDATE. With descending order
    // the low shard would still be free while the high one is blocked.
    let conflict = sqlx::query(
        "SELECT 1 FROM runlimit_gcra_shards WHERE capacity_shard = 0 FOR KEY SHARE NOWAIT",
    )
    .execute(&db.pool)
    .await
    .unwrap_err();
    assert_eq!(
        conflict.as_database_error().unwrap().code().as_deref(),
        Some("55P03")
    );
    sqlx::query(
        "INSERT INTO runlimit_gcra (config_fingerprint, subject_key, tat_scaled, expires_at_ms)
         SELECT $1, $2, observed_at_ms + 1000, observed_at_ms + 1000
         FROM runlimit_gcra_shards WHERE capacity_shard = 255",
    )
    .bind(policy.fingerprint().as_bytes().as_slice())
    .bind(high.as_bytes().as_slice())
    .execute(&mut *blocker)
    .await
    .unwrap();
    blocker.commit().await.unwrap();
    assert!(matches!(
        pending.await.unwrap().view(),
        runlimit_core::BatchDecisionView::Denied { index: 0, .. }
    ));
    assert_eq!(db.row_count().await, 1);
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn disagreeing_expiry_rolls_back_before_consuming_quota() {
    let db = Database::new().await;
    let wrong = runlimit_postgres::ADMIT_RUNLIMIT_GCRA_SQL
        .replace("CREATE FUNCTION", "CREATE OR REPLACE FUNCTION")
        .replace(
            "written_expiry := next_expiries[i];",
            "written_expiry := next_expiries[i] + 1;",
        );
    sqlx::raw_sql(sqlx::AssertSqlSafe(wrong))
        .execute(&db.pool)
        .await
        .unwrap();
    let policy = policy(1, 1000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let err = db.limiter().check(&check).await.unwrap_err();
    assert_eq!(
        err.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    assert!(
        matches!(err, runlimit_postgres::CheckError::StorageInvariant(ref problem)
        if problem.detail() == "GCRA admission disagrees with its evaluation")
    );
    assert_eq!(db.row_count().await, 0);
    assert_eq!(db.watermark().await, 0);
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn migration_removes_named_default_execute_grants() {
    let db = Database::unmigrated().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA {} GRANT EXECUTE ON FUNCTIONS TO pg_monitor",
        db.schema
    )))
    .execute(&db.pool)
    .await
    .unwrap();
    db.limiter().migrate().await.unwrap();
    let grants: (bool, bool) = sqlx::query_as(
        "SELECT has_function_privilege('pg_monitor', 'runlimit_gcra_capacity_change()', 'EXECUTE'),
                has_function_privilege('pg_monitor',
                'runlimit_gcra_admit(bytea[],bytea[],bigint[],bigint[],bigint[],bigint[],bigint)', 'EXECUTE')",
    ).fetch_one(&db.pool).await.unwrap();
    assert_eq!(grants, (true, false));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn missing_shard_is_rejected_before_touching_the_locked_counter_table() {
    let db = Database::new().await;
    sqlx::query("DELETE FROM runlimit_gcra_shards WHERE capacity_shard = 0")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE runlimit_gcra IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let policy = policy(1, 1000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let err = db.limiter().check(&check).await.unwrap_err();
    blocker.rollback().await.unwrap();
    assert_invariant(&err, "GCRA capacity ledger is missing a shard");
    db.teardown().await;
}

fn assert_invariant(err: &runlimit_postgres::CheckError, expected: &str) {
    assert_eq!(
        err.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    let runlimit_postgres::CheckError::StorageInvariant(problem) = err else {
        panic!("expected storage invariant, got {err:?}");
    };
    assert_eq!(problem.detail(), expected);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn inconsistent_expired_counter_is_rejected_before_any_write_trigger_runs() {
    let db = Database::new().await;
    let policy = policy(1, 1000, 1);
    db.seed_historical_counter(&policy).await;
    sqlx::raw_sql(
        "UPDATE runlimit_gcra SET tat_scaled = 1000, expires_at_ms = 0;
         CREATE FUNCTION forbid_write() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'inconsistent counter reached upsert'; END $$;
         CREATE TRIGGER reject_counter BEFORE INSERT OR UPDATE ON runlimit_gcra
         FOR EACH ROW EXECUTE FUNCTION forbid_write();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let err = db.limiter().check(&check).await.unwrap_err();
    assert_invariant(&err, "GCRA expiry disagrees with theoretical arrival time");
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn suppressed_writes_preserve_the_counter_and_watermark_invariants() {
    let db = Database::new().await;
    let policy = policy(1, 1000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let limiter = db.limiter();
    sqlx::raw_sql(
        "CREATE FUNCTION skip_write() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RETURN NULL; END $$;
         CREATE TRIGGER skip_counter BEFORE INSERT ON runlimit_gcra
         FOR EACH ROW EXECUTE FUNCTION skip_write();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let err = limiter.check(&check).await.unwrap_err();
    assert_invariant(&err, "GCRA upsert count disagrees with the batch");
    sqlx::raw_sql(
        "DROP TRIGGER skip_counter ON runlimit_gcra;
         CREATE TRIGGER skip_watermark BEFORE UPDATE OF observed_at_ms ON runlimit_gcra_shards
         FOR EACH ROW EXECUTE FUNCTION skip_write();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let err = limiter.check(&check).await.unwrap_err();
    assert_invariant(&err, "GCRA watermark count disagrees with the shards");
    assert_eq!(db.row_count().await, 0);
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn successful_admission_executes_only_the_opening_check_and_one_call() {
    let mut db = Database::new().await;
    let pool = db.additional_pool(1).await;
    let policy = policy(1, 1000, 1);
    let check = Check::new(subject(1, 0, &policy).bind(&policy));
    let limiter = runlimit_postgres::PostgresGcraLimiter::new(pool.clone(), db.limiter_schema());
    assert!(limiter.check(&check).await.unwrap().permits_request());
    // On a dedicated connection the plan counters also catch repeated
    // executions of one cached timeout refresh.
    let executions: Vec<(bool, bool, i64)> = sqlx::query_as(
        "SELECT statement LIKE '%WITH checked (schema_missing%',
                statement LIKE '%FROM runlimit_gcra_admit(%', generic_plans + custom_plans
         FROM pg_prepared_statements
         WHERE statement NOT LIKE '%pg_prepared_statements%'
           AND statement NOT LIKE 'SET search_path = %'
           AND statement <> 'SELECT current_schemas(false)' ORDER BY 1 DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(executions, [(true, false, 1), (false, true, 1)]);
    db.teardown().await;
}
