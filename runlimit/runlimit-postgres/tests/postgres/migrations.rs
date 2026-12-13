use super::*;

const TEST_HOST_MIGRATION_VERSION: i64 = 20_260_722_000_000;
const PUBLISHED_CREATE_MIGRATION_VERSION: i64 = 20_260_723_000_000;
const FILLFACTOR_MIGRATION_VERSION: i64 = 20_260_725_000_000;
const CARDINALITY_MIGRATION_VERSION: i64 = 20_260_726_000_000;
const PUBLISHED_CREATE_MIGRATION_SHA384: [u8; 48] = [
    0x31, 0xd9, 0x3f, 0xde, 0x98, 0xc2, 0x36, 0x4a, 0x33, 0x06, 0x2e, 0x37, 0x35, 0x08, 0xf5, 0x63,
    0xb4, 0x86, 0xdf, 0x28, 0x98, 0xf8, 0xe7, 0x73, 0x65, 0x91, 0x8e, 0x81, 0xda, 0x89, 0x80, 0xa8,
    0xe7, 0x4b, 0xf9, 0xc6, 0x30, 0x22, 0xd2, 0x51, 0xae, 0xb3, 0xd5, 0x80, 0x67, 0xe9, 0x80, 0xec,
];

#[test]
fn published_create_migration_is_immutable_and_later_migrations_are_additive() {
    let migrations = MIGRATOR.iter().collect::<Vec<_>>();

    assert!(migrations.len() >= 3);
    assert_eq!(migrations[0].version, PUBLISHED_CREATE_MIGRATION_VERSION);
    assert_eq!(migrations[1].version, FILLFACTOR_MIGRATION_VERSION);
    assert_eq!(migrations[2].version, CARDINALITY_MIGRATION_VERSION);
    assert_eq!(
        migrations[0].checksum.as_ref(),
        PUBLISHED_CREATE_MIGRATION_SHA384
    );
    assert_eq!(
        migrations[0].sql.as_ref(),
        CREATE_RUNLIMIT_FIXED_WINDOWS_SQL
    );
    assert_eq!(
        migrations[1].sql.as_ref(),
        SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL
    );
    assert_eq!(
        migrations[2].sql.as_ref(),
        BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL
    );
    assert!(!CREATE_RUNLIMIT_FIXED_WINDOWS_SQL.contains("fillfactor"));
    assert!(SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL.contains("SET (fillfactor = 80)"));
    assert!(BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL.contains("GENERATED ALWAYS"));
    assert!(BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL.contains("65536"));
    assert!(
        BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL
            .contains("runlimit_fixed_windows_immutable_storage_key")
    );
}

async fn migration_schema(maximum_connections: u32) -> IsolatedSchema {
    IsolatedSchema::create("migration", maximum_connections).await
}

async fn run_test_host_migrations(pool: &PgPool) {
    let mut migrator = sqlx::migrate!("./tests/host-migrations");
    migrator.set_ignore_missing(true);
    migrator
        .run(pool)
        .await
        .expect("apply host migrations configured to ignore unrelated versions");
}

async fn counter_table_options(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        r"
SELECT COALESCE(reloptions, ARRAY[]::TEXT[])
FROM pg_catalog.pg_class
WHERE oid = 'runlimit_fixed_windows'::regclass
",
    )
    .fetch_one(pool)
    .await
    .expect("read counter table storage options")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn migration_coexists_with_an_ignore_missing_host_and_discards_errors() {
    let fixture = migration_schema(1).await;
    let pool = fixture.pool.clone();
    let limiter = fixture.fixed_window_limiter();

    run_test_host_migrations(&pool).await;
    limiter
        .migrate()
        .await
        .expect("Runlimit accepts the host migration version");
    run_test_host_migrations(&pool).await;
    limiter
        .migrate()
        .await
        .expect("Runlimit migration remains repeatable");

    let mut expected_versions = MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .collect::<Vec<_>>();
    let applied_versions =
        sqlx::query_scalar::<_, i64>("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .expect("read shared migration history");
    expected_versions.push(TEST_HOST_MIGRATION_VERSION);
    expected_versions.sort_unstable();
    assert_eq!(applied_versions, expected_versions);

    let tables_exist = sqlx::query_as::<_, (bool, bool)>(
        r"
SELECT
    to_regclass('runlimit_test_host_marker') IS NOT NULL,
    to_regclass('runlimit_fixed_windows') IS NOT NULL
",
    )
    .fetch_one(&pool)
    .await
    .expect("check both migration products");
    assert_eq!(tables_exist, (true, true));

    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = $2")
        .bind(vec![0_u8; 48])
        .bind(PUBLISHED_CREATE_MIGRATION_VERSION)
        .execute(&pool)
        .await
        .expect("corrupt Runlimit checksum for the failure-path test");
    let locked_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .expect("read migration backend PID");

    let error = limiter
        .migrate()
        .await
        .expect_err("modified migration checksum must fail");
    assert!(matches!(
        error,
        runlimit_postgres::MigrateError::Migration(
            sqlx::migrate::MigrateError::VersionMismatch(version)
        ) if version == PUBLISHED_CREATE_MIGRATION_VERSION
    ));

    let replacement_backend: i32 = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool),
    )
    .await
    .expect("failed migration releases the only pool slot")
    .expect("replacement connection is usable");
    assert_ne!(
        replacement_backend, locked_backend,
        "the possibly locked migration session must not return to the pool"
    );

    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn migration_upgrades_the_published_0_1_table_additively() {
    let fixture = migration_schema(1).await;
    let pool = fixture.pool.clone();
    let existing_policy = unique_policy("migration-capacity-backfill", 2, Duration::from_mins(1));
    let existing_subject = key(154);
    let published_create_migration = MIGRATOR
        .iter()
        .find(|migration| migration.version == PUBLISHED_CREATE_MIGRATION_VERSION)
        .expect("published create migration remains bundled");

    let mut connection = pool
        .acquire()
        .await
        .expect("acquire published-migration setup connection");
    connection
        .ensure_migrations_table("_sqlx_migrations")
        .await
        .expect("create published migration history");
    connection
        .apply("_sqlx_migrations", published_create_migration)
        .await
        .expect("apply published create migration");
    drop(connection);
    insert_counter_window(&pool, &existing_policy, existing_subject, -1, 60).await;

    assert!(
        !counter_table_options(&pool)
            .await
            .iter()
            .any(|option| option.starts_with("fillfactor=")),
        "the published 0.1.0 migration unexpectedly contains storage tuning"
    );

    let limiter = fixture.fixed_window_limiter();
    limiter
        .migrate()
        .await
        .expect("apply additive migrations to the published schema");

    let applied_versions =
        sqlx::query_scalar::<_, i64>("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .expect("read upgraded migration history");
    let expected_versions = MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .collect::<Vec<_>>();
    assert_eq!(applied_versions, expected_versions);
    let table_options = counter_table_options(&pool).await;
    assert!(
        table_options.iter().any(|option| option == "fillfactor=80"),
        "upgraded table options do not reserve space for HOT updates: {table_options:?}"
    );
    let expected_shard = capacity_shard_for(&existing_policy, existing_subject);
    let stored_shard: i16 = sqlx::query_scalar(
        r"
SELECT capacity_shard
FROM runlimit_fixed_windows
WHERE config_fingerprint = $1 AND subject_key = $2
",
    )
    .bind(existing_policy.fingerprint().as_bytes().as_slice())
    .bind(existing_subject.as_bytes().as_slice())
    .fetch_one(&pool)
    .await
    .expect("read generated shard for pre-migration row");
    assert_eq!(stored_shard, expected_shard);
    assert_eq!(capacity_row_count(&pool, expected_shard).await, 1);
    assert_eq!(
        delete_counter(&pool, &existing_policy, existing_subject).await,
        1
    );
    assert_eq!(capacity_row_count(&pool, expected_shard).await, 0);

    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn cancelling_migration_discards_its_session_lock() {
    let fixture = migration_schema(1).await;
    let setup_pool = fixture.admin_pool.clone();
    let pool = fixture.pool.clone();
    let schema = fixture.schema.clone();
    run_test_host_migrations(&pool).await;
    let migration_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .expect("read migration backend PID");

    let mut blocker = setup_pool
        .begin()
        .await
        .expect("begin migration metadata blocker");
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE {schema}._sqlx_migrations IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut *blocker)
    .await
    .expect("block migration metadata access");

    let limiter = fixture.fixed_window_limiter();
    let migration_task = tokio::spawn({
        let limiter = limiter.clone();
        async move { limiter.migrate().await }
    });

    let mut observed_session_lock = false;
    for _ in 0..100 {
        observed_session_lock = sqlx::query_scalar(
            r"
SELECT EXISTS (
    SELECT 1
    FROM pg_catalog.pg_locks
    WHERE
        pid = $1
        AND locktype = 'advisory'
        AND granted
)
",
        )
        .bind(migration_backend)
        .fetch_one(&setup_pool)
        .await
        .expect("inspect migration advisory lock");
        if observed_session_lock {
            break;
        }
        assert!(
            !migration_task.is_finished(),
            "migration unexpectedly finished while metadata was locked"
        );
        sleep(Duration::from_millis(10)).await;
    }
    assert!(
        observed_session_lock,
        "migration never reached its session advisory lock"
    );

    migration_task.abort();
    let cancelled = migration_task
        .await
        .expect_err("aborted migration task must be cancelled");
    assert!(cancelled.is_cancelled());
    blocker
        .rollback()
        .await
        .expect("release migration metadata blocker");

    let replacement_backend: i32 = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool),
    )
    .await
    .expect("cancelled migration releases the only pool slot")
    .expect("replacement connection is usable");
    assert_ne!(
        replacement_backend, migration_backend,
        "the cancelled migration session must not return to the pool"
    );
    tokio::time::timeout(Duration::from_secs(2), limiter.migrate())
        .await
        .expect("the cancelled session lock was released")
        .expect("Runlimit migration succeeds after cancellation");

    drop(limiter);
    fixture.teardown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn migration_sets_counter_key_fillfactor_and_retains_metadata() {
    let pool = test_pool(1).await;
    let primary_key_columns = sqlx::query_scalar::<_, String>(
        r"
SELECT attributes.attname::TEXT
FROM pg_catalog.pg_constraint AS constraints
CROSS JOIN LATERAL unnest(constraints.conkey)
    WITH ORDINALITY AS key_columns(attnum, position)
INNER JOIN pg_catalog.pg_attribute AS attributes
    ON attributes.attrelid = constraints.conrelid
    AND attributes.attnum = key_columns.attnum
WHERE
    constraints.conrelid = 'runlimit_fixed_windows'::regclass
    AND constraints.contype = 'p'
ORDER BY key_columns.position
",
    )
    .fetch_all(&pool)
    .await
    .expect("read migrated primary-key columns");
    assert_eq!(primary_key_columns, ["config_fingerprint", "subject_key"]);

    let table_options = counter_table_options(&pool).await;
    assert!(
        table_options.iter().any(|option| option == "fillfactor=80"),
        "migrated table options do not reserve space for HOT updates: {table_options:?}"
    );

    let policy = unique_policy("counter-key-metadata", 3, Duration::from_mins(1));
    let subject = key(155);
    let limiter = test_limiter(pool.clone());
    assert!(
        limiter
            .check(&Check::new(subject.bind(&policy)))
            .await
            .expect("admit metadata test check")
            .permits_request()
    );
    let metadata = sqlx::query_as::<_, (String, String)>(
        r"
SELECT policy_id, scope_id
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
    .expect("read retained policy metadata by counter key");

    let deleted_rows = delete_counter(&pool, &policy, subject).await;
    drop(limiter);
    pool.close().await;

    assert_eq!(metadata.0, policy.id().as_str());
    assert_eq!(metadata.1, policy.scope().as_str());
    assert_eq!(deleted_rows, 1);
}
