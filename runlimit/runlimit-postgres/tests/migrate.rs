//! Live coverage of the migration path every `PostgreSQL` limiter shares.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests provision and inspect database state with their own SQL"
)]
mod support;

use std::time::Duration;

use runlimit_postgres::{
    MigrateError, PostgresGcraLimiter, PostgresLimiter, PostgresSchema,
    attempts::PostgresAttemptLimiter,
};
use sqlx::PgPool;
use support::IsolatedSchema;

#[derive(Clone, Copy, Debug)]
enum Storage {
    FixedWindow,
    Gcra,
    Attempts,
}

impl Storage {
    const ALL: [Self; 3] = [Self::FixedWindow, Self::Gcra, Self::Attempts];

    async fn migrate(self, pool: &PgPool, schema: PostgresSchema) -> Result<(), MigrateError> {
        match self {
            Self::FixedWindow => PostgresLimiter::new(pool.clone(), schema).migrate().await,
            Self::Gcra => {
                PostgresGcraLimiter::new(pool.clone(), schema)
                    .migrate()
                    .await
            }
            Self::Attempts => {
                PostgresAttemptLimiter::new(pool.clone(), schema)
                    .migrate()
                    .await
            }
        }
    }

    /// One table this history installs.
    const fn table(self) -> &'static str {
        match self {
            Self::FixedWindow => "runlimit_fixed_windows",
            Self::Gcra => "runlimit_gcra",
            Self::Attempts => "runlimit_attempts",
        }
    }
}

async fn backend(pool: &PgPool) -> i32 {
    tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(pool),
    )
    .await
    .expect("the only pool slot is available")
    .expect("the pooled connection is usable")
}

/// Counts the advisory locks `session` holds, read from another session.
async fn advisory_locks_held(admin_pool: &PgPool, session: i32) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_locks \
         WHERE pid = $1 AND locktype = 'advisory' AND granted",
    )
    .bind(session)
    .fetch_one(admin_pool)
    .await
    .expect("read the migration session's advisory locks")
}

/// Whether `table` exists in `schema`, read from another session.
async fn table_in(admin_pool: &PgPool, schema: &str, table: &str) -> bool {
    sqlx::query_scalar(
        "SELECT pg_catalog.to_regclass(pg_catalog.quote_ident($1) || '.' || $2) IS NOT NULL",
    )
    .bind(schema)
    .bind(table)
    .fetch_one(admin_pool)
    .await
    .expect("look the migrated table up")
}

// The session keeps the pinned `search_path` and, after a failure, may hold
// the migrator's session-scoped lock, so it never returns to the pool.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn every_migration_retires_its_session() {
    for storage in Storage::ALL {
        // One connection: a retired session is replaced, a returned one is reused.
        let fixture = IsolatedSchema::create("migrate", 1).await;
        let schema = fixture.limiter_schema();
        let first = backend(&fixture.pool).await;

        storage
            .migrate(&fixture.pool, schema.clone())
            .await
            .unwrap_or_else(|error| panic!("{storage:?} installs its schema: {error}"));
        let second = backend(&fixture.pool).await;
        assert_ne!(
            second, first,
            "{storage:?} retires its session after a successful migration"
        );
        assert_eq!(
            advisory_locks_held(&fixture.admin_pool, second).await,
            0,
            "the replacement session holds no migration lock"
        );
        storage
            .migrate(&fixture.pool, schema.clone())
            .await
            .unwrap_or_else(|error| panic!("{storage:?} migration is repeatable: {error}"));
        let third = backend(&fixture.pool).await;

        // A checksum error occurs after SQLx takes its session advisory lock.
        sqlx::query("UPDATE _sqlx_migrations SET checksum = $1")
            .bind(vec![0_u8; 48])
            .execute(&fixture.pool)
            .await
            .expect("corrupt the applied checksums for the failure path");
        let error = storage
            .migrate(&fixture.pool, schema)
            .await
            .expect_err("a modified migration checksum must fail");
        assert!(
            matches!(
                error,
                MigrateError::Migration(sqlx::migrate::MigrateError::VersionMismatch(_))
            ),
            "{storage:?} reported {error}"
        );
        assert_ne!(
            backend(&fixture.pool).await,
            third,
            "{storage:?} must not return a possibly locked migration session to the pool"
        );

        fixture.teardown().await;
    }
}

// The pool's sessions search the default schema, yet each history installs
// in the limiter's schema, where its checks then find it.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn migrations_install_in_the_limiter_schema_whatever_the_pool_searches() {
    for storage in Storage::ALL {
        let fixture = IsolatedSchema::create("pinned_migrate", 1).await;
        storage
            .migrate(&fixture.admin_pool, fixture.limiter_schema())
            .await
            .unwrap_or_else(|error| panic!("{storage:?} installs its schema: {error}"));
        assert!(
            table_in(&fixture.admin_pool, &fixture.schema, storage.table()).await,
            "{storage:?} created {} in the limiter schema",
            storage.table()
        );
        assert!(
            table_in(&fixture.admin_pool, &fixture.schema, "_sqlx_migrations").await,
            "{storage:?} keeps its history in the limiter schema"
        );
        fixture.teardown().await;
    }
}

#[path = "support/routing_probe.rs"]
mod routing_probe;

#[test]
fn ambient_pghostaddr_is_rejected_before_opening_any_pool() {
    routing_probe::assert_refused(
        "migrations_install_in_the_limiter_schema_whatever_the_pool_searches",
        support::endpoint::TEST_DATABASE_URL,
    );
}
