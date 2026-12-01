use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::postgres_container::{FIXTURE_TRANSPORT_QUERY, admin_database_url, fixture_options};

mod name;
use name::DatabaseName;

const TEST_DB_CONNECTION_BUDGET_ENV: &str = "RUNLEDGER_TEST_DB_CONNECTION_BUDGET";
const DEFAULT_TEST_DB_CONNECTION_BUDGET: usize = 64;
const DEFAULT_CREATE_DATABASE_PERMITS: u32 = 9;

static EPHEMERAL_DB_CONNECTION_BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();

#[derive(Debug)]
pub struct TestDbConnectionBudgetPermit {
    _permit: OwnedSemaphorePermit,
}

pub async fn setup_ephemeral_pool(
    prefix: &str,
    max_connections: u32,
) -> (PgPool, EphemeralDatabase) {
    let (pool, database) = setup_unmigrated_ephemeral_pool(prefix, max_connections).await;

    let migrations_dir = runledger_migrations_dir();
    let migrator = sqlx::migrate::Migrator::new(migrations_dir.as_path())
        .await
        .expect("load migrations");
    migrator.run(&pool).await.expect("run migrations");
    (pool, database)
}

pub async fn setup_ephemeral_pool_with_untracked_migrations(
    prefix: &str,
    max_connections: u32,
) -> (PgPool, EphemeralDatabase) {
    let (pool, database) = setup_unmigrated_ephemeral_pool(prefix, max_connections).await;
    apply_untracked_runledger_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, database)
}

pub async fn setup_unmigrated_ephemeral_pool(
    prefix: &str,
    max_connections: u32,
) -> (PgPool, EphemeralDatabase) {
    let permit = acquire_ephemeral_db_permit(max_connections.saturating_add(1)).await;
    let database = create_ephemeral_database_with_permit(prefix, permit)
        .await
        .expect("create ephemeral database");
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .connect_with(fixture_options(database.url()).expect("resolve fixture connection"))
        .await
        .expect("connect postgres");
    (pool, database)
}

async fn apply_untracked_runledger_migrations(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    for migration_path in runledger_migration_paths()? {
        // SQL comes from the repository-owned migration bundle.
        let sql = std::fs::read_to_string(&migration_path)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await?;
    }
    Ok(())
}

fn runledger_migration_paths() -> Result<Vec<PathBuf>, std::io::Error> {
    let mut paths = std::fs::read_dir(runledger_migrations_dir())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;

    paths.retain(|path| path.extension().is_some_and(|ext| ext == "sql"));
    paths.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".up.sql"))
    });
    paths.sort();
    Ok(paths)
}

fn runledger_migrations_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

pub async fn teardown_ephemeral_pool(pool: PgPool, database: EphemeralDatabase) {
    pool.close().await;
    database.teardown().await.expect("drop ephemeral database");
}

pub struct EphemeralDatabase {
    name: DatabaseName,
    url: String,
    cleanup: DatabaseCleanup,
}

enum DatabaseCleanup {
    Armed {
        admin: Arc<PgConnectOptions>,
        permit: OwnedSemaphorePermit,
    },
    Complete,
}

impl std::fmt::Debug for EphemeralDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralDatabase")
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

impl EphemeralDatabase {
    #[must_use]
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn teardown(mut self) -> Result<(), sqlx::Error> {
        if let DatabaseCleanup::Armed { admin, .. } = &self.cleanup {
            drop_database_at(admin, &self.name).await?;
            self.cleanup = DatabaseCleanup::Complete;
        }
        Ok(())
    }
}

impl Drop for EphemeralDatabase {
    fn drop(&mut self) {
        let DatabaseCleanup::Armed { admin, permit } =
            std::mem::replace(&mut self.cleanup, DatabaseCleanup::Complete)
        else {
            return;
        };
        let name = self.name.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _permit = permit;
                let _ = drop_database_at(&admin, &name).await;
            });
        }
    }
}

pub async fn create_ephemeral_database(prefix: &str) -> Result<EphemeralDatabase, sqlx::Error> {
    let permit = acquire_ephemeral_db_permit(DEFAULT_CREATE_DATABASE_PERMITS).await;
    create_ephemeral_database_with_permit(prefix, permit).await
}

async fn create_ephemeral_database_with_permit(
    prefix: &str,
    permit: OwnedSemaphorePermit,
) -> Result<EphemeralDatabase, sqlx::Error> {
    let admin_url = admin_database_url().await;
    let admin = fixture_options(admin_url)?;
    create_database_at(admin_url, admin, prefix, permit).await
}

async fn create_database_at(
    admin_url: &str,
    admin: PgConnectOptions,
    prefix: &str,
    permit: OwnedSemaphorePermit,
) -> Result<EphemeralDatabase, sqlx::Error> {
    let name = DatabaseName::generate(prefix);
    let url = with_database_name(admin_url, name.as_str());
    let pool = connect_admin_pool(admin).await?;
    // The generated name consists of ASCII letters, digits and underscores.
    let create_sql = format!("CREATE DATABASE {}", name.as_str());
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(create_sql))
        .execute(&pool)
        .await;
    // Arm cleanup at acknowledgement, before the next await can be cancelled.
    let database = result.map(|_| EphemeralDatabase {
        name,
        url,
        cleanup: DatabaseCleanup::Armed {
            admin: pool.connect_options(),
            permit,
        },
    });
    pool.close().await;
    database
}

pub async fn acquire_test_db_connection_budget(
    requested_permits: u32,
) -> TestDbConnectionBudgetPermit {
    TestDbConnectionBudgetPermit {
        _permit: acquire_ephemeral_db_permit(requested_permits).await,
    }
}

async fn acquire_ephemeral_db_permit(requested_permits: u32) -> OwnedSemaphorePermit {
    let budget = ephemeral_db_connection_budget();
    let budget_size = ephemeral_db_connection_budget_size();
    let permits = requested_permits.max(1);
    assert!(
        permits as usize <= budget_size,
        "ephemeral database requested {permits} connection permits, exceeding {TEST_DB_CONNECTION_BUDGET_ENV}={budget_size}"
    );
    budget
        .acquire_many_owned(permits)
        .await
        .expect("ephemeral database connection budget should not be closed")
}

fn ephemeral_db_connection_budget() -> Arc<Semaphore> {
    EPHEMERAL_DB_CONNECTION_BUDGET
        .get_or_init(|| Arc::new(Semaphore::new(ephemeral_db_connection_budget_size())))
        .clone()
}

fn ephemeral_db_connection_budget_size() -> usize {
    std::env::var(TEST_DB_CONNECTION_BUDGET_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_TEST_DB_CONNECTION_BUDGET)
}

/// Drop a database by name on the currently admitted admin endpoint.
/// Lowercase fixture identifiers are used exactly, including consecutive
/// underscores. Other free-form input uses the historical prefix normalization.
/// Prefer [`EphemeralDatabase::teardown`] for an acquired fixture.
pub async fn drop_database(database_name: &str) -> Result<(), sqlx::Error> {
    let admin_url = admin_database_url().await;
    drop_database_at(
        &fixture_options(admin_url)?,
        &DatabaseName::from_input(database_name),
    )
    .await
}

async fn drop_database_at(
    admin: &PgConnectOptions,
    name: &DatabaseName,
) -> Result<(), sqlx::Error> {
    let admin_pool = connect_admin_pool(admin.clone()).await?;
    let result = terminate_and_drop(&admin_pool, name).await;
    admin_pool.close().await;
    result
}

async fn terminate_and_drop(admin_pool: &PgPool, name: &DatabaseName) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_terminate_backend(pid)
         FROM pg_stat_activity
         WHERE datname = $1
           AND pid <> pg_backend_pid()",
    )
    .bind(name.as_str())
    .execute(admin_pool)
    .await?;

    let drop_sql = format!("DROP DATABASE IF EXISTS {}", name.as_str());
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop_sql))
        .execute(admin_pool)
        .await?;

    Ok(())
}

async fn connect_admin_pool(admin: PgConnectOptions) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin)
        .await
}

/// Replace the admin URL's database, dropping whatever followed it, and
/// append the fixture's plaintext transport. The admin URL's query is never
/// carried over.
fn with_database_name(admin_url: &str, database_name: &str) -> String {
    // Cut the query and fragment first: either may contain a '/'.
    let location = admin_url.split(['?', '#']).next().unwrap_or(admin_url);
    let (base, _) = location
        .rsplit_once('/')
        .expect("DATABASE_URL must include database name");
    format!("{base}/{database_name}{FIXTURE_TRANSPORT_QUERY}")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn derived_database_urls_carry_only_the_fixture_transport() {
        // External admin URLs: the query is dropped and the plaintext pin added.
        assert_eq!(
            with_database_name("postgres://u:p@db.invalid:5432/postgres", "lease_1",),
            "postgres://u:p@db.invalid:5432/lease_1?sslmode=disable"
        );
        assert_eq!(
            with_database_name(
                "postgres://u:p@db.invalid:5432/postgres?%64bname=other&statement-cache-capacity=0",
                "lease_1",
            ),
            "postgres://u:p@db.invalid:5432/lease_1?sslmode=disable"
        );
        // A '/' inside the query must not be taken for the database path.
        assert_eq!(
            with_database_name(
                "postgres://u:p@db.invalid:5432/postgres?sslrootcert=/etc/ssl/ca.pem#a/b",
                "lease_1",
            ),
            "postgres://u:p@db.invalid:5432/lease_1?sslmode=disable"
        );
        // Owned container: the transport is re-appended, never the admin query.
        assert_eq!(
            with_database_name(
                &crate::postgres_container::postgres_admin_url(5432),
                "lease_1",
            ),
            "postgres://runledger:runledger@127.0.0.1:5432/lease_1?sslmode=disable"
        );
        // External fixture: the lease carries the plaintext pin and nothing
        // else from the admin URL, and SQLx reads it as sslmode=disable.
        let external = with_database_name(
            "postgres://u:p@db.invalid:5432/postgres?sslmode=disable",
            "lease_1",
        );
        assert_eq!(
            external,
            "postgres://u:p@db.invalid:5432/lease_1?sslmode=disable"
        );
        let options: sqlx::postgres::PgConnectOptions = external.parse().expect("lease URL parses");
        assert!(matches!(
            options.get_ssl_mode(),
            sqlx::postgres::PgSslMode::Disable
        ));
    }

    const CLEANUP_ATTEMPTS: usize = 100;
    const CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
    static LIFECYCLE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn setup_modes_preserve_migration_history_semantics() {
        let _guard = LIFECYCLE_TEST_LOCK.lock().await;
        let (pool, database) = setup_unmigrated_ephemeral_pool("support_unmigrated", 1).await;
        assert!(!relation_exists(&pool, "job_queue").await);
        assert!(!relation_exists(&pool, "_sqlx_migrations").await);
        teardown_ephemeral_pool(pool, database).await;

        let (pool, database) =
            setup_ephemeral_pool_with_untracked_migrations("support_untracked", 1).await;
        assert!(relation_exists(&pool, "job_queue").await);
        assert!(!relation_exists(&pool, "_sqlx_migrations").await);
        teardown_ephemeral_pool(pool, database).await;

        let (pool, database) = setup_ephemeral_pool("support_tracked", 1).await;
        assert!(relation_exists(&pool, "job_queue").await);
        assert!(relation_exists(&pool, "_sqlx_migrations").await);
        teardown_ephemeral_pool(pool, database).await;
    }

    #[tokio::test]
    async fn explicit_teardown_preserves_identity_and_releases_exact_permit_count() {
        let _guard = LIFECYCLE_TEST_LOCK.lock().await;
        let available_before = ephemeral_db_connection_budget().available_permits();
        let max_connections = 3;
        let reserved_permits = max_connections as usize + 1;
        assert!(available_before >= reserved_permits);

        let (pool, database) =
            setup_unmigrated_ephemeral_pool("support_explicit_teardown", max_connections).await;
        let name = database.name().to_owned();
        let url = database.url().to_owned();

        assert_eq!(
            ephemeral_db_connection_budget().available_permits(),
            available_before - reserved_permits
        );
        assert_eq!(database.name(), name);
        assert_eq!(database.url(), url);
        assert!(
            url.split('?')
                .next()
                .is_some_and(|location| location.ends_with(&format!("/{name}")))
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT current_database()")
                .fetch_one(&pool)
                .await
                .expect("read current database"),
            name
        );
        record_postgres_version(&pool).await;

        teardown_ephemeral_pool(pool, database).await;

        assert!(!database_exists(&name).await);
        assert_eq!(
            ephemeral_db_connection_budget().available_permits(),
            available_before
        );
    }

    #[tokio::test]
    async fn drop_fallback_cleans_database_and_releases_exact_permit_count() {
        let _guard = LIFECYCLE_TEST_LOCK.lock().await;
        let available_before = ephemeral_db_connection_budget().available_permits();
        let max_connections = 2;
        let reserved_permits = max_connections as usize + 1;
        let (pool, database) =
            setup_unmigrated_ephemeral_pool("support_drop_fallback", max_connections).await;
        let name = database.name().to_owned();

        assert_eq!(
            ephemeral_db_connection_budget().available_permits(),
            available_before - reserved_permits
        );
        pool.close().await;
        drop(database);

        wait_for_database_cleanup_and_permits(&name, available_before).await;
    }

    #[tokio::test]
    async fn panic_path_runs_drop_fallback_without_leaking_permits() {
        let _guard = LIFECYCLE_TEST_LOCK.lock().await;
        let available_before = ephemeral_db_connection_budget().available_permits();
        let max_connections = 1;
        let reserved_permits = max_connections as usize + 1;
        let (pool, database) =
            setup_unmigrated_ephemeral_pool("support_panic_fallback", max_connections).await;
        let name = database.name().to_owned();

        assert_eq!(
            ephemeral_db_connection_budget().available_permits(),
            available_before - reserved_permits
        );
        let panic_task = tokio::spawn(async move {
            let _pool = pool;
            let _database = database;
            panic!("intentional lifecycle panic");
        });
        assert!(panic_task.await.expect_err("task should panic").is_panic());

        wait_for_database_cleanup_and_permits(&name, available_before).await;
    }

    async fn record_postgres_version(pool: &PgPool) {
        let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
            .fetch_one(pool)
            .await
            .expect("read PostgreSQL server_version");
        let server_version_num =
            sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
                .fetch_one(pool)
                .await
                .expect("read PostgreSQL server_version_num");
        eprintln!(
            "db lifecycle PostgreSQL server_version={server_version} server_version_num={server_version_num}"
        );
        assert!(
            server_version_num >= 180_000,
            "db lifecycle tests require PostgreSQL 18+, got {server_version} ({server_version_num})"
        );
    }

    async fn wait_for_database_cleanup_and_permits(
        database_name: &str,
        expected_available_permits: usize,
    ) {
        for _ in 0..CLEANUP_ATTEMPTS {
            if !database_exists(database_name).await
                && ephemeral_db_connection_budget().available_permits()
                    == expected_available_permits
            {
                return;
            }
            tokio::time::sleep(CLEANUP_POLL_INTERVAL).await;
        }

        panic!(
            "database {database_name} or its permits were not cleaned up; database_exists={} available_permits={} expected_available_permits={expected_available_permits}",
            database_exists(database_name).await,
            ephemeral_db_connection_budget().available_permits(),
        );
    }

    async fn database_exists(database_name: &str) -> bool {
        let admin_pool = connect_admin_pool(
            fixture_options(admin_database_url().await).expect("resolve admin options"),
        )
        .await
        .expect("connect admin pool");
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)",
        )
        .bind(database_name)
        .fetch_one(&admin_pool)
        .await
        .expect("query database existence");
        admin_pool.close().await;
        exists
    }

    async fn relation_exists(pool: &PgPool, name: &str) -> bool {
        sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
            .bind(name)
            .fetch_one(pool)
            .await
            .expect("query relation existence")
    }
}

#[cfg(test)]
mod cleanup_tests;
