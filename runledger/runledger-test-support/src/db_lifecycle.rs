use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::postgres_container::{admin_database_url, migrated_template_cell};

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

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum MigrationSet {
    Tracked,
    Through(i64),
    Untracked,
}

/// Opens a separate writable database with the bundled SQLx migration history.
/// Pass both returned values to [`teardown_ephemeral_pool`] to await removal.
pub async fn setup_ephemeral_pool(
    prefix: &str,
    max_connections: u32,
) -> (PgPool, EphemeralDatabase) {
    setup_migrated_pool(prefix, max_connections, MigrationSet::Tracked).await
}

/// Opens a separate database with SQLx history through the given bundled migration.
/// Only process-owned servers retain sealed templates between tests.
pub async fn setup_ephemeral_pool_through(
    prefix: &str,
    max_connections: u32,
    version: i64,
) -> (PgPool, EphemeralDatabase) {
    setup_migrated_pool(prefix, max_connections, MigrationSet::Through(version)).await
}

pub async fn setup_ephemeral_pool_with_untracked_migrations(
    prefix: &str,
    max_connections: u32,
) -> (PgPool, EphemeralDatabase) {
    setup_migrated_pool(prefix, max_connections, MigrationSet::Untracked).await
}

async fn setup_migrated_pool(
    prefix: &str,
    max_connections: u32,
    migrations: MigrationSet,
) -> (PgPool, EphemeralDatabase) {
    let mut permit = acquire_ephemeral_db_permit(max_connections.saturating_add(1)).await;
    if let Some(cell) = migrated_template_cell(migrations).await {
        let template = cell
            .get_or_init(|| build_migrated_template(&mut permit, migrations))
            .await;
        return setup_reserved_pool(prefix, max_connections, permit, template).await;
    }

    let (pool, database) =
        setup_reserved_pool(prefix, max_connections, permit, DEFAULT_TEMPLATE).await;
    migrate(&pool, migrations).await;
    (pool, database)
}

async fn migrate(pool: &PgPool, migrations: MigrationSet) {
    if migrations == MigrationSet::Untracked {
        apply_untracked_runledger_migrations(pool)
            .await
            .expect("run migrations");
        return;
    }
    let migrations_dir = runledger_migrations_dir();
    let migrator = sqlx::migrate::Migrator::new(migrations_dir.as_path())
        .await
        .expect("load migrations");
    if let MigrationSet::Through(version) = migrations {
        assert!(
            migrator.version_exists(version),
            "unknown migration {version}"
        );
        migrator
            .run_to(version, pool)
            .await
            .expect("run migrations");
    } else {
        migrator.run(pool).await.expect("run migrations");
    }
}

async fn build_migrated_template(
    reservation: &mut OwnedSemaphorePermit,
    migrations: MigrationSet,
) -> String {
    let permit = reservation
        .split(2)
        .expect("template needs a migration connection and an admin connection");
    let (pool, database) =
        setup_reserved_pool("runledger_template", 1, permit, DEFAULT_TEMPLATE).await;
    migrate(&pool, migrations).await;
    pool.close().await;
    let DatabaseCleanup::Armed { admin, .. } = &database.cleanup else {
        unreachable!("a new template owns its admin connection")
    };
    let seal = format!("ALTER DATABASE {} ALLOW_CONNECTIONS false", database.name());
    sqlx::raw_sql(sqlx::AssertSqlSafe(seal))
        .execute(admin)
        .await
        .expect("seal migrated template");
    admin.close().await;
    database.retain_in_owned_container(reservation)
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
        .connect(database.url())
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
        admin: PgPool,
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
    let admin: PgConnectOptions = admin_url.parse()?;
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
    let url = derive_lease_url(admin_url, name.as_str())?;
    let pool = connect_admin_pool(admin).await?;
    // Both identifiers are generated locally or the fixed default template.
    let create_sql = format!("CREATE DATABASE {} TEMPLATE {template}", name.as_str());
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(create_sql))
        .execute(&pool)
        .await;
    // Arm cleanup at acknowledgement, before the next await can be cancelled.
    match result {
        Ok(_) => Ok(EphemeralDatabase {
            name,
            url,
            cleanup: DatabaseCleanup::Armed {
                admin: pool,
                permit,
            },
        }),
        Err(error) => {
            pool.close().await;
            Err(error)
        }
    }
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

/// Drop a database by exact lowercase identifier (other free-form input is normalized), ignoring names absent from `pg_database`.
/// Prefer [`EphemeralDatabase::teardown`] for an acquired fixture.
/// Migration: `drop_database("fixture__1")` now targets that exact name instead of collapsing underscores to `"fixture_1"`.
pub async fn drop_database(database_name: &str) -> Result<(), sqlx::Error> {
    let admin: PgConnectOptions = admin_database_url().await.parse()?;
    let pool = connect_admin_pool(admin).await?;
    drop_database_at(&pool, &DatabaseName::from_input(database_name)).await
}

async fn drop_database_at(admin_pool: &PgPool, name: &DatabaseName) -> Result<(), sqlx::Error> {
    let result = terminate_and_drop(admin_pool, name).await;
    admin_pool.close().await;
    result
}

async fn terminate_and_drop(admin_pool: &PgPool, name: &DatabaseName) -> Result<(), sqlx::Error> {
    let mut connection = admin_pool.acquire().await?;
    // Compare as text: casting the input to PostgreSQL's name type would
    // truncate it. Only a catalog-confirmed, quoted identifier reaches DDL.
    let identifier: Option<String> = sqlx::query_scalar(
        "SELECT pg_catalog.quote_ident(datname::text) FROM pg_catalog.pg_database WHERE datname::text = $1",
    )
    .bind(name.as_str())
    .fetch_optional(&mut *connection)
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
    .execute(&mut *connection)
    .await?;

    let drop_sql = format!("DROP DATABASE IF EXISTS {identifier}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop_sql))
        .execute(&mut *connection)
        .await?;

    Ok(())
}

async fn connect_admin_pool(admin: PgConnectOptions) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin)
        .await
}

pub(crate) fn validate_external_admin_url(admin_url: &str) {
    let _: PgConnectOptions = admin_url
        .parse()
        .expect("RUNLEDGER_TEST_ADMIN_DATABASE_URL must be a valid PostgreSQL URL");
    for probe in ["runledger_probe_a", "runledger_probe_b"] {
        derive_lease_url(admin_url, probe).expect(
            "RUNLEDGER_TEST_ADMIN_DATABASE_URL must not override the derived database name via query parameters",
        );
    }
}

fn derive_lease_url(admin_url: &str, database_name: &str) -> Result<String, sqlx::Error> {
    let derived = with_database_name(admin_url, database_name);
    let parsed: PgConnectOptions = derived.parse()?;
    if parsed.get_database() != Some(database_name) {
        return Err(sqlx::Error::Configuration(
            "derived ephemeral database URL does not select the generated database".into(),
        ));
    }
    Ok(derived)
}

fn with_database_name(admin_url: &str, database_name: &str) -> String {
    let without_fragment = admin_url.split_once('#').map_or(admin_url, |(url, _)| url);
    let (without_query, query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(path, query)| {
            (path, Some(query))
        });
    let (scheme, rest) = without_query
        .split_once("://")
        .expect("DATABASE_URL must include scheme");
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    let base = format!("{scheme}://{authority}/{database_name}");
    let Some(query) = query else {
        return base;
    };
    let preserved: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            !pair.is_empty() && pair.split_once('=').map_or(*pair, |(key, _)| key) != "dbname"
        })
        .collect();
    if preserved.is_empty() {
        base
    } else {
        format!("{base}?{}", preserved.join("&"))
    }
}

#[cfg(test)]
static LIFECYCLE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const CLEANUP_ATTEMPTS: usize = 100;
    const CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn setup_modes_preserve_migration_history_semantics() {
        let _guard = LIFECYCLE_TEST_LOCK.lock().await;
        let (pool, database) = setup_unmigrated_ephemeral_pool("support_unmigrated", 1).await;
        assert!(!relation_exists(&pool, "job_queue").await);
        assert!(!relation_exists(&pool, "_sqlx_migrations").await);
        apply_untracked_runledger_migrations(&pool)
            .await
            .expect("apply migrations to a fresh database");
        let direct_attributes = database_attributes(&pool).await;
        teardown_ephemeral_pool(pool, database).await;

        let (pool, database) =
            setup_ephemeral_pool_with_untracked_migrations("support_untracked", 1).await;
        assert!(relation_exists(&pool, "job_queue").await);
        assert!(!relation_exists(&pool, "_sqlx_migrations").await);
        assert_eq!(database_attributes(&pool).await, direct_attributes);
        teardown_ephemeral_pool(pool, database).await;

        let (pool, database) = setup_ephemeral_pool("support_tracked", 1).await;
        assert!(relation_exists(&pool, "job_queue").await);
        assert!(relation_exists(&pool, "_sqlx_migrations").await);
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
        if let Some(cell) = migrated_template_cell(MigrationSet::Tracked).await {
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
        let path_part = url.split_once('?').map_or(url.as_str(), |(path, _)| path);
        assert!(path_part.ends_with(&format!("/{name}")));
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
        let server_version_num = crate::record_postgres_server_version(pool, "db lifecycle").await;
        assert!(
            server_version_num >= 180_000,
            "db lifecycle tests require PostgreSQL 18+, got {server_version_num}"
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
            admin_database_url()
                .await
                .parse()
                .expect("resolve admin options"),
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

    #[test]
    fn with_database_name_preserves_hostaddr_and_strips_dbname_and_fragment() {
        use sqlx::ConnectOptions as _;

        let derived = with_database_name(
            "postgres://u:p@db.example:5432/postgres?hostaddr=192.0.2.1&host=db.example&dbname=postgres#frag",
            "ephemeral_1",
        );
        assert_eq!(
            derived,
            "postgres://u:p@db.example:5432/ephemeral_1?hostaddr=192.0.2.1&host=db.example"
        );
        let parsed: PgConnectOptions = derived.parse().expect("parse derived lease URL");
        assert_eq!(parsed.get_host(), "db.example");
        assert_eq!(parsed.get_database(), Some("ephemeral_1"));
        assert!(
            parsed
                .to_url_lossy()
                .query_pairs()
                .any(|(k, v)| k == "hostaddr" && v == "192.0.2.1")
        );
        assert_eq!(
            with_database_name("postgres://u:p@/postgres?host=/var/run/postgresql", "db_2"),
            "postgres://u:p@/db_2?host=/var/run/postgresql"
        );
        validate_external_admin_url(
            "postgres://u:p@db.example:5432/postgres?hostaddr=192.0.2.1&host=db.example",
        );
    }

    #[test]
    fn validate_external_admin_url_and_derive_lease_reject_encoded_dbname_overrides() {
        for bad in [
            "postgres://u:p@db.example:5432/postgres?%64bname=other&hostaddr=192.0.2.1",
            "postgres://u:p@db.example:5432/postgres?%64bname=runledger_probe&hostaddr=192.0.2.1",
            "postgres://u:p@db.example:5432/postgres?%64bname=runledger_probe_a&hostaddr=192.0.2.1",
        ] {
            assert!(
                std::panic::catch_unwind(|| validate_external_admin_url(bad)).is_err(),
                "expected external admin validation to reject {bad}"
            );
            assert!(
                derive_lease_url(bad, "generated_ephemeral_42").is_err(),
                "expected lease derivation to reject {bad} for generated database name"
            );
        }
    }

    #[tokio::test]
    async fn ephemeral_database_debug_omits_url_and_query_password() {
        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.try_acquire_owned().expect("permit");
        let admin = PgConnectOptions::new_without_pgpass()
            .host("db.example")
            .hostaddr(std::net::Ipv4Addr::new(192, 0, 2, 1))
            .username("user")
            .password("admin-secret")
            .database("postgres");
        let mut database = EphemeralDatabase {
            name: DatabaseName::from_input("ephemeral_42"),
            url: "postgres://user:authority-secret@db.example:5432/ephemeral_42?password=query-secret&hostaddr=192.0.2.1".to_owned(),
            cleanup: DatabaseCleanup::Armed {
                admin: PgPoolOptions::new().max_connections(1).connect_lazy_with(admin),
                permit,
            },
        };
        let formatted = format!("{database:?}");
        database.cleanup = DatabaseCleanup::Complete;
        assert!(formatted.contains("ephemeral_42"));
        for secret in [
            "authority-secret",
            "query-secret",
            "admin-secret",
            "192.0.2.1",
            "db.example",
        ] {
            assert!(
                !formatted.contains(secret),
                "Debug exposed {secret}: {formatted}"
            );
        }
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

#[cfg(test)]
mod template_tests;
