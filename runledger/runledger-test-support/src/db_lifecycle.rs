use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::postgres_container::{
    FIXTURE_TRANSPORT_QUERY, admin_database_url, fixture_options, migrated_template_cell,
};

mod name;
use name::DatabaseName;

const TEST_DB_CONNECTION_BUDGET_ENV: &str = "RUNLEDGER_TEST_DB_CONNECTION_BUDGET";
const DEFAULT_TEST_DB_CONNECTION_BUDGET: usize = 64;
const DEFAULT_CREATE_DATABASE_PERMITS: u32 = 9;
const DEFAULT_TEMPLATE: &str = "template1";

static EPHEMERAL_DB_CONNECTION_BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();

#[derive(Debug)]
pub struct TestDbConnectionBudgetPermit {
    _permit: OwnedSemaphorePermit,
}

/// Opens a separate writable database with the bundled SQLx migration history.
/// A process-owned container clones its sealed, migrated template. An external
/// cluster applies the migrations to the new database. Pass both returned
/// values to [`teardown_ephemeral_pool`] to await removal.
pub async fn setup_ephemeral_pool(
    prefix: &str,
    max_connections: u32,
) -> (PgPool, EphemeralDatabase) {
    let mut permit = acquire_ephemeral_db_permit(max_connections.saturating_add(1)).await;
    if let Some(cell) = migrated_template_cell().await {
        let template = cell
            .get_or_init(|| build_migrated_template(&mut permit))
            .await;
        return setup_reserved_pool(prefix, max_connections, permit, template).await;
    }

    let (pool, database) =
        setup_reserved_pool(prefix, max_connections, permit, DEFAULT_TEMPLATE).await;
    migrate(&pool).await;
    (pool, database)
}

async fn migrate(pool: &PgPool) {
    let migrations_dir = runledger_migrations_dir();
    let migrator = sqlx::migrate::Migrator::new(migrations_dir.as_path())
        .await
        .expect("load migrations");
    migrator.run(pool).await.expect("run migrations");
}

async fn build_migrated_template(reservation: &mut OwnedSemaphorePermit) -> String {
    // Admission has already reserved this caller's capacity. Use one of its
    // permits for the migration and admin connections in sequence.
    let permit = reservation
        .split(1)
        .expect("pool reservation includes an admin connection");
    let (pool, database) =
        setup_reserved_pool("runledger_template", 1, permit, DEFAULT_TEMPLATE).await;
    migrate(&pool).await;
    pool.close().await;
    let admin = connect_admin_pool(
        fixture_options(admin_database_url().await).expect("resolve template admin"),
    )
    .await
    .expect("connect template admin");
    let seal = format!("ALTER DATABASE {} ALLOW_CONNECTIONS false", database.name());
    sqlx::raw_sql(sqlx::AssertSqlSafe(seal))
        .execute(&admin)
        .await
        .expect("seal migrated template");
    admin.close().await;
    database.retain_in_owned_container(reservation)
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
    setup_reserved_pool(prefix, max_connections, permit, DEFAULT_TEMPLATE).await
}

async fn setup_reserved_pool(
    prefix: &str,
    max_connections: u32,
    permit: OwnedSemaphorePermit,
    template: &str,
) -> (PgPool, EphemeralDatabase) {
    let database = create_ephemeral_database_with_permit(prefix, permit, template)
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
    // The sealed template lasts until its private container is removed. An
    // interrupted build still owns ordinary database cleanup until this point.
    fn retain_in_owned_container(mut self, reservation: &mut OwnedSemaphorePermit) -> String {
        let DatabaseCleanup::Armed { permit, .. } =
            std::mem::replace(&mut self.cleanup, DatabaseCleanup::Complete)
        else {
            unreachable!("only a newly sealed database can transfer its reservation")
        };
        reservation.merge(permit);
        self.name.as_str().to_owned()
    }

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
            let result = drop_database_at(admin, &self.name).await;
            // Disarm once the awaited drop settles so a returned error neither
            // spawns a duplicate Drop task nor holds the permit behind it;
            // cancellation before completion still leaves cleanup Armed.
            self.cleanup = DatabaseCleanup::Complete;
            result?;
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
    create_ephemeral_database_with_permit(prefix, permit, DEFAULT_TEMPLATE).await
}

async fn create_ephemeral_database_with_permit(
    prefix: &str,
    permit: OwnedSemaphorePermit,
    template: &str,
) -> Result<EphemeralDatabase, sqlx::Error> {
    let admin_url = admin_database_url().await;
    let admin = fixture_options(admin_url)?;
    create_database_at(admin_url, admin, prefix, permit, template).await
}

async fn create_database_at(
    admin_url: &str,
    admin: PgConnectOptions,
    prefix: &str,
    permit: OwnedSemaphorePermit,
    template: &str,
) -> Result<EphemeralDatabase, sqlx::Error> {
    let name = DatabaseName::generate(prefix);
    let url = with_database_name(admin_url, name.as_str());
    let pool = connect_admin_pool(admin).await?;
    // Both identifiers are generated locally or the fixed default template.
    let create_sql = format!("CREATE DATABASE {} TEMPLATE {template}", name.as_str());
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
/// A name with no exact catalog entry is a no-op, including an overlength
/// identifier that PostgreSQL would truncate when parsing a DDL statement.
/// Migration: `drop_database("fixture__1")` now removes that exact identifier.
/// Pass `"fixture_1"` to remove the previously normalized name.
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
    // Compare as text: casting the input to PostgreSQL's name type would
    // truncate it. Only a catalog-confirmed, quoted identifier reaches DDL.
    let identifier: Option<String> = sqlx::query_scalar(
        "SELECT pg_catalog.quote_ident(datname::text) FROM pg_catalog.pg_database WHERE datname::text = $1",
    )
    .bind(name.as_str())
    .fetch_optional(admin_pool)
    .await?;
    let Some(identifier) = identifier else {
        return Ok(());
    };

    sqlx::query(
        "SELECT pg_terminate_backend(pid)
         FROM pg_stat_activity
         WHERE datname::text = $1
           AND pid <> pg_backend_pid()",
    )
    .bind(name.as_str())
    .execute(admin_pool)
    .await?;

    let drop_sql = format!("DROP DATABASE IF EXISTS {identifier}");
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
        let direct_attributes = database_attributes(&pool).await;
        teardown_ephemeral_pool(pool, database).await;

        let (pool, database) = setup_ephemeral_pool("support_tracked", 1).await;
        assert!(relation_exists(&pool, "job_queue").await);
        assert!(relation_exists(&pool, "_sqlx_migrations").await);
        // PostgreSQL clones relations but gives the new database its own ACL
        // and role settings. Catch any migration that makes these differ.
        assert_eq!(database_attributes(&pool).await, direct_attributes);
        teardown_ephemeral_pool(pool, database).await;
    }

    async fn database_attributes(pool: &PgPool) -> (Option<String>, Vec<String>) {
        sqlx::query_as(
            "SELECT datacl::text, ARRAY(SELECT format('%s=%s', setrole, setconfig)
             FROM pg_db_role_setting WHERE setdatabase = d.oid ORDER BY setrole)
             FROM pg_database d WHERE datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .expect("read database grants and settings")
    }

    #[tokio::test]
    async fn tracked_databases_isolate_schema_and_migration_history() {
        let _guard = LIFECYCLE_TEST_LOCK.lock().await;
        let available = ephemeral_db_connection_budget().available_permits();
        let (first, database) = setup_ephemeral_pool("isolated", 1).await;
        assert_eq!(
            ephemeral_db_connection_budget().available_permits(),
            available - 2
        );
        let original_name = database.name().to_owned();
        let history =
            "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version";
        let expected = sqlx::query_as::<_, (i64, Vec<u8>)>(history)
            .fetch_all(&first)
            .await
            .expect("read original history");
        assert!(!expected.is_empty());
        sqlx::raw_sql("CREATE TABLE fixture_private (id int); DELETE FROM _sqlx_migrations")
            .execute(&first)
            .await
            .expect("change this database");
        teardown_ephemeral_pool(first, database).await;

        let (second, database) = setup_ephemeral_pool("isolated", 1).await;
        assert_ne!(database.name(), original_name);
        assert!(!relation_exists(&second, "fixture_private").await);
        assert_eq!(
            sqlx::query_as::<_, (i64, Vec<u8>)>(history)
                .fetch_all(&second)
                .await
                .expect("read independent history"),
            expected
        );
        if let Some(cell) = migrated_template_cell().await {
            let name = cell.get().expect("owned template published");
            let sealed: bool =
                sqlx::query_scalar("SELECT NOT datallowconn FROM pg_database WHERE datname = $1")
                    .bind(name)
                    .fetch_one(&second)
                    .await
                    .expect("inspect migrated template");
            assert!(sealed);
        }
        teardown_ephemeral_pool(second, database).await;
        assert_eq!(
            ephemeral_db_connection_budget().available_permits(),
            available
        );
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
