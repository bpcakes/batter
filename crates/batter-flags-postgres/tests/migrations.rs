//! PostgreSQL 18 flags migrations.
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "schema compatibility assertions"
)]
#[path = "support/fixture.rs"]
mod fixture;
use batter_flags_postgres::*;
use fixture::*;
use sha2::{Digest, Sha384};
use sqlx::{
    Row, SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
};

#[test]
fn first_migration_checksum_is_immutable() {
    let checksum: String = Sha384::digest(CREATE_FLAGS_SQL.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        checksum,
        "f6604c5f0ee26d8f375ee68d85ee08ad4ab4ed4b211345946e68cc2ea17cec9e8644304edccc78569f8bb4777c63d359"
    );
    assert_eq!(
        MIGRATOR.iter().next().unwrap().checksum.as_ref(),
        Sha384::digest(CREATE_FLAGS_SQL.as_bytes()).as_slice()
    );
    assert_eq!(REQUIRED_SCHEMA_REVISION, 2);
}

#[test]
fn second_migration_checksum_is_immutable() {
    let checksum: String = Sha384::digest(INDEX_AUDIT_BY_FLAG_SQL.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        checksum,
        "9e0c73283eba1a7c2de9f878368500971682cef6c42bdf13aaba58cd125812587291164c6a1deea957e78249df157f33"
    );
    let migrations: Vec<_> = MIGRATOR.iter().collect();
    assert_eq!(migrations.len(), MIGRATIONS as usize);
    assert_eq!(
        migrations[1].checksum.as_ref(),
        Sha384::digest(INDEX_AUDIT_BY_FLAG_SQL.as_bytes()).as_slice()
    );
}

#[test]
fn publication_identity_migration_checksum_is_immutable() {
    assert_eq!(
        Sha384::digest(PUBLICATION_IDENTITY_SQL.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        "a2e3ea5fc56cf36fbe978bb35584345bfdd3ccc931e802a9cfbe9584f95b1398a23d64132229a449d660624f1997175b"
    );
    assert_eq!(
        MIGRATOR.iter().nth(2).unwrap().checksum.as_ref(),
        Sha384::digest(PUBLICATION_IDENTITY_SQL.as_bytes()).as_slice()
    );
}

const MIGRATIONS: i64 = 3;

fn flags_ledger_entry(version: i64) -> Migrator {
    let mut migrator = Migrator::with_migrations(vec![Migration::new(
        version,
        "fixture".into(),
        MigrationType::Simple,
        "SELECT 1".into_sql_str(),
        false,
    )]);
    migrator.create_schema("flags");
    migrator.dangerous_set_table_name("flags._sqlx_migrations");
    migrator.set_ignore_missing(true);
    migrator
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_newer_successful_flags_migration_survives_the_store_migrator() {
    let f = Fixture::migrated().await;
    let newer = MIGRATOR.iter().next_back().unwrap().version + 1;
    flags_ledger_entry(newer).run(&f.pool).await.unwrap();
    f.store.migrate(deadline()).await.unwrap();
    assert_eq!(applied(&f).await, MIGRATIONS + 1);
    assert!(matches!(
        MIGRATOR.run(&f.pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(version)) if version == newer
    ));
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_known_flags_migration_with_a_different_checksum_is_rejected() {
    use std::error::Error;
    let f = Fixture::new().await;
    let known = MIGRATOR.iter().next().unwrap().version;
    flags_ledger_entry(known).run(&f.pool).await.unwrap();
    let error = f.store.migrate(deadline()).await.unwrap_err();
    let native = std::iter::successors(error.source(), |&source| source.source())
        .find_map(|source| source.downcast_ref::<sqlx::Error>());
    assert!(matches!(
        native, Some(sqlx::Error::Migrate(cause))
        if matches!(cause.as_ref(), sqlx::migrate::MigrateError::VersionMismatch(version) if *version == known)
    ));
    assert_eq!(applied(&f).await, 1);
    f.close().await;
}

fn host() -> Migrator {
    Migrator::with_migrations(vec![Migration::new(
        1,
        "host".into(),
        MigrationType::Simple,
        "CREATE TABLE public.host_data(id integer)".into_sql_str(),
        false,
    )])
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn migration_lock_budget_applies_before_the_first_migration_transaction() {
    use sqlx::migrate::Migrate;
    use std::{error::Error, time::Duration};
    let f = Fixture::new().await;
    let mut holder = f.pool.acquire().await.unwrap();
    holder.lock().await.unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(f.lease.database_url())
        .await
        .unwrap();
    let store = PooledStore::new(
        pool.clone(),
        StoreTiming::new(
            Duration::from_secs(2),
            Duration::from_secs(3),
            Duration::from_millis(75),
            Duration::from_secs(2),
        )
        .unwrap(),
    );
    let started = tokio::time::Instant::now();
    let error = store.migrate(deadline()).await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "lock budget must precede the whole operation deadline"
    );
    assert_eq!(pool.size(), 0);
    let mut cause: &(dyn Error + 'static) = &error;
    let mut states = Vec::new();
    loop {
        if let Some(native) = cause.downcast_ref::<sqlx::Error>()
            && let Some(db) = native.as_database_error()
        {
            states.push(db.code().unwrap().into_owned());
        }
        match cause.source() {
            Some(next) => cause = next,
            None => break,
        }
    }
    assert!(
        states.iter().any(|c| c == "55P03"),
        "retain the actual server lock-timeout error"
    );
    holder.unlock().await.unwrap();
    drop(holder);
    store.migrate(deadline()).await.unwrap();
    assert_eq!(
        pool.size(),
        0,
        "migration settings must not leak through pool reuse"
    );
    pool.close().await;
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn native_migration_owner_inherits_all_limits_into_native_transactions() {
    use std::time::Duration;
    let f = Fixture::new().await;
    let owner = batter_core::operation::OperationOwner::new(Duration::from_secs(3)).unwrap();
    let lease = batter_sqlx::PgLease::acquire(&f.pool, owner.context())
        .await
        .unwrap();
    let migrator = Migrator::with_migrations(vec![Migration::new(1, "limits".into(), MigrationType::Simple,
        "CREATE TABLE public.observed_limits AS SELECT current_setting('statement_timeout') AS statement, current_setting('lock_timeout') AS lock, current_setting('idle_in_transaction_session_timeout') AS idle".into_sql_str(), false)]);
    let limits = batter_sqlx::PgMigrationTimeouts::new(
        Duration::from_secs(60),
        Duration::from_millis(200),
        Duration::from_millis(300),
    )
    .unwrap();
    lease
        .migrate_until(
            &migrator,
            limits,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    let (statement, lock, idle): (f64, f64, f64) = sqlx::query_as("SELECT extract(epoch FROM statement::interval)::float8, extract(epoch FROM lock::interval)::float8, extract(epoch FROM idle::interval)::float8 FROM public.observed_limits")
        .fetch_one(&f.pool).await.unwrap();
    assert!(statement > 0.0 && statement <= 2.0);
    assert_eq!(lock, 0.2);
    assert_eq!(idle, 0.3);
    f.close().await;
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn dedicated_ledger_coexists_in_both_orders_and_strict_host_stays_strict() {
    for order in ["host_first", "flags_first"] {
        let f = Fixture::new().await;
        if order == "host_first" {
            host().run(&f.pool).await.unwrap();
        }
        f.store.migrate(deadline()).await.unwrap();
        if order == "flags_first" {
            host().run(&f.pool).await.unwrap();
        }
        host().run(&f.pool).await.unwrap();
        MIGRATOR.run(&f.pool).await.unwrap();
        let flags: i64 = sqlx::query_scalar("SELECT count(*) FROM flags._sqlx_migrations")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(flags, MIGRATIONS);
        let mut foreign = Migrator::with_migrations(vec![Migration::new(
            2,
            "foreign".into(),
            MigrationType::Simple,
            "CREATE TABLE public.foreign_data(id integer)".into_sql_str(),
            false,
        )]);
        foreign.set_ignore_missing(true);
        foreign.run(&f.pool).await.unwrap();
        assert!(matches!(
            host().run(&f.pool).await,
            Err(sqlx::migrate::MigrateError::VersionMissing(2))
        ));
        f.store.migrate(deadline()).await.unwrap();
        f.close().await;
    }
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn v1_column_lists_and_definer_privileges_are_pinned() {
    let f = Fixture::migrated().await;
    let tables = [
        ("flag_control", "singleton version schema_revision"),
        (
            "flag_audit",
            "version flag_name operation actor reason guard recorded_by before_state after_state recorded_at",
        ),
        (
            "flag_state",
            "name kind value_type state created_version updated_version archived_version created_at updated_at",
        ),
        (
            "flag_catalogs",
            "manifest_digest manifest first_seen last_referenced_at",
        ),
        (
            "flag_catalog_entries",
            "manifest_digest key kind value_type variants expiry only_in flip_discipline",
        ),
        (
            "flag_processes",
            "process_id application environment build manifest_digest snapshot_source snapshot_version declared_revision declared_shared_revision row_encoding held_keys held_overflow floor_engaged_keys floor_overflow liveness_seconds retention_seconds expires_at started_at last_seen_at stopped_at",
        ),
    ];
    for (table, columns) in tables {
        let rows=sqlx::query("SELECT column_name,is_nullable,column_default FROM information_schema.columns WHERE table_schema='flags' AND table_name=$1 ORDER BY ordinal_position").bind(table).fetch_all(&f.pool).await.unwrap();
        let expected: Vec<_> = columns.split_whitespace().collect();
        for name in &expected {
            assert!(
                rows.iter()
                    .any(|r| r.get::<String, _>("column_name") == *name),
                "missing {table}.{name}"
            );
        }
        for row in rows {
            let name: String = row.get("column_name");
            if !expected.contains(&name.as_str()) {
                assert!(
                    row.get::<String, _>("is_nullable") == "YES"
                        || row.get::<Option<String>, _>("column_default").is_some(),
                    "new required column breaks v1 insert: {table}.{name}"
                );
            }
        }
    }
    let routines=sqlx::query("SELECT prosecdef,proconfig,NOT EXISTS (SELECT FROM aclexplode(p.proacl) a WHERE a.grantee=0 AND privilege_type='EXECUTE') AS revoked FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname='flags'").fetch_all(&f.pool).await.unwrap();
    assert_eq!(routines.len(), 6);
    for row in routines {
        assert!(row.get::<bool, _>("prosecdef"));
        assert!(row.get::<bool, _>("revoked"));
        assert_eq!(
            row.get::<Vec<String>, _>("proconfig"),
            ["search_path=pg_catalog, pg_temp"]
        );
    }
    f.close().await;
}

const FLAGS_ON_PATH: &str = "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET search_path = public, flags', current_database()); END $$";
const DEFAULT_PATH: &str =
    "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I RESET search_path', current_database()); END $$";

async fn database_search_path(f: &Fixture, statement: &'static str) {
    sqlx::query(statement).execute(&f.pool).await.unwrap();
}

async fn fresh_pool(f: &Fixture) -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(f.lease.database_url())
        .await
        .unwrap()
}

async fn flags_schema_exists(f: &Fixture) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_catalog.pg_namespace WHERE nspname = 'flags')",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn applied(f: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM flags._sqlx_migrations")
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn migrate_refuses_a_session_whose_search_path_resolves_into_flags() {
    let f = Fixture::new().await;
    database_search_path(&f, FLAGS_ON_PATH).await;
    let pool = fresh_pool(&f).await;
    let store = PooledStore::new(pool.clone(), timing());
    {
        use sqlx::migrate::Migrate;
        let mut holder = f.pool.acquire().await.unwrap();
        holder.lock().await.unwrap();
        let first = store.migrate(deadline()).await.unwrap_err();
        assert_eq!(first.class(), ErrorClass::SearchPath);
        holder.unlock().await.unwrap();
    }
    let first = store.migrate(deadline()).await.unwrap_err();
    assert_eq!(first.class(), ErrorClass::SearchPath);
    assert!(
        !flags_schema_exists(&f).await,
        "a refused first migration creates and applies nothing"
    );
    pool.close().await;

    database_search_path(&f, DEFAULT_PATH).await;
    let pool = fresh_pool(&f).await;
    PooledStore::new(pool.clone(), timing())
        .migrate(deadline())
        .await
        .unwrap();
    assert_eq!(applied(&f).await, MIGRATIONS);
    pool.close().await;

    database_search_path(&f, FLAGS_ON_PATH).await;
    let pool = fresh_pool(&f).await;
    let again = PooledStore::new(pool.clone(), timing())
        .migrate(deadline())
        .await
        .unwrap_err();
    assert_eq!(again.class(), ErrorClass::SearchPath);
    assert_eq!(applied(&f).await, MIGRATIONS);
    pool.close().await;
    database_search_path(&f, DEFAULT_PATH).await;
    f.close().await;
}
