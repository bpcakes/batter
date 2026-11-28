//! The cases a migration must get right while it waits for, or holds,
//! `SQLx`'s migration lock: a schema renamed or replaced during the wait, a
//! session's temporary objects, and releasing the lock before returning.

use super::*;

/// `SQLx`'s migration lock id for `database`, as `sqlx-postgres` derives it:
/// a fixed salt times the CRC-32 (`ISO-HDLC`) of the database name.
fn sqlx_migration_lock_id(database: &str) -> i64 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in database.bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    0x3d32_ad9e * i64::from(!crc)
}

/// Holds `SQLx`'s migration lock on one admin session, so a migration
/// started now waits for it after its own schema check.
struct HeldMigrationLock {
    session: sqlx::pool::PoolConnection<sqlx::Postgres>,
    lock: i64,
}

impl HeldMigrationLock {
    async fn take(admin: &PgPool) -> Self {
        let database: String =
            sqlx::query_scalar("SELECT pg_catalog.current_database()::pg_catalog.text")
                .fetch_one(admin)
                .await
                .expect("read the database name");
        let lock = sqlx_migration_lock_id(&database);
        let mut session = admin.acquire().await.expect("hold one admin session");
        sqlx::query("SELECT pg_catalog.pg_advisory_lock($1)")
            .bind(lock)
            .execute(&mut *session)
            .await
            .expect("take SQLx's migration lock first");
        Self { session, lock }
    }

    /// Waits until the migration's session, `migrator`, waits for this lock.
    async fn wait_for(&self, admin: &PgPool, migrator: i32) -> bool {
        // pg_locks shows an advisory key's high and low 32 bits.
        let bits = self.lock.cast_unsigned();
        let classid = u32::try_from(bits >> 32).expect("the high half fits");
        let objid = u32::try_from(bits & 0xFFFF_FFFF).expect("the low half fits");
        for _ in 0..200 {
            let waiters: i64 = sqlx::query_scalar(
                "SELECT pg_catalog.count(*) FROM pg_catalog.pg_locks \
                 WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1 \
                 AND classid = $1::pg_catalog.oid AND objid = $2::pg_catalog.oid \
                 AND pid = $3 AND database = (SELECT oid FROM pg_catalog.pg_database \
                                 WHERE datname = pg_catalog.current_database())",
            )
            .bind(i64::from(classid))
            .bind(i64::from(objid))
            .bind(migrator)
            .fetch_one(admin)
            .await
            .expect("read the migration lock's waiters");
            if waiters > 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    async fn release(mut self) {
        sqlx::query("SELECT pg_catalog.pg_advisory_unlock($1)")
            .bind(self.lock)
            .execute(&mut *self.session)
            .await
            .expect("release SQLx's migration lock");
    }
}

/// Whether `schema` holds `table`.
async fn holds(admin: &PgPool, schema: &str, table: &str) -> bool {
    sqlx::query_scalar(
        "SELECT pg_catalog.to_regclass(pg_catalog.concat(pg_catalog.quote_ident($1), '.', $2)) \
         IS NOT NULL",
    )
    .bind(schema)
    .bind(table)
    .fetch_one(admin)
    .await
    .expect("look the table up")
}

// If the schema is renamed while `migrate` waits for SQLx's lock, the
// migration's session has no schema to create objects in, so it fails
// rather than creating its tables and history in `pg_temp`, which an
// unrelated temporary table on the session would otherwise make available.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_schema_renamed_during_migration_fails_it() {
    let admin = admin_pool(2).await;
    let name = unique("rl_renamed");
    let moved = format!("{name}_moved");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let held = HeldMigrationLock::take(&admin).await;
    let pool = hostile_pool(&format!("{name}, pg_catalog")).await;
    let limiter =
        PostgresAttemptLimiter::new(pool.clone(), PostgresSchema::new(name.clone()).unwrap());
    // The pool's one session is the one the migration uses.
    let migrator: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .expect("read the migration session's backend");
    let migration = tokio::spawn(async move { limiter.migrate().await });
    let waited = held.wait_for(&admin, migrator).await;
    administer(&admin, format!("ALTER SCHEMA {name} RENAME TO {moved}")).await;
    held.release().await;
    let result = migration.await.expect("join the migration");
    let installed = holds(&admin, &moved, "runlimit_attempts").await;
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {moved} CASCADE")).await;
    assert!(waited, "the migration waited for SQLx's lock");
    assert!(
        matches!(result, Err(MigrateError::SchemaChanged)),
        "a migration whose schema vanished while it waited refuses: {result:?}"
    );
    assert!(!installed, "nothing was installed in the renamed schema");
}

// If another schema takes the name while `migrate` waits for SQLx's lock,
// the migration refuses before any DDL, so neither schema is touched.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_schema_replaced_during_migration_is_reported() {
    let admin = admin_pool(2).await;
    let name = unique("rl_replaced");
    let moved = format!("{name}_moved");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let held = HeldMigrationLock::take(&admin).await;
    let pool = session_pool(&format!("{name}, pg_catalog"), "").await;
    let limiter =
        PostgresAttemptLimiter::new(pool.clone(), PostgresSchema::new(name.clone()).unwrap());
    // The pool's one session is the one the migration uses.
    let migrator: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .expect("read the migration session's backend");
    let migration = tokio::spawn(async move { limiter.migrate().await });
    let waited = held.wait_for(&admin, migrator).await;
    administer(
        &admin,
        format!("ALTER SCHEMA {name} RENAME TO {moved}; CREATE SCHEMA {name}"),
    )
    .await;
    held.release().await;
    let result = migration.await.expect("join the migration");
    let mut touched = Vec::new();
    for schema in [&name, &moved] {
        for table in ["runlimit_attempts", "_sqlx_migrations"] {
            if holds(&admin, schema, table).await {
                touched.push(format!("{schema}.{table}"));
            }
        }
    }
    pool.close().await;
    administer(
        &admin,
        format!("DROP SCHEMA {moved} CASCADE; DROP SCHEMA {name} CASCADE"),
    )
    .await;
    assert!(waited, "the migration waited for SQLx's lock");
    assert!(
        matches!(result, Err(MigrateError::SchemaChanged)),
        "a migration whose schema was replaced while it waited refuses: {result:?}"
    );
    assert!(
        touched.is_empty(),
        "no DDL reached either schema: {touched:?}"
    );
}

// A pooled session may hold temporary objects that PostgreSQL searches ahead
// of the catalog for type and relation names; `migrate` discards them, so
// its tables get catalog column types and its history lands in the schema.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_migration_discards_the_sessions_temporary_objects() {
    let admin = admin_pool(1).await;
    let name = unique("rl_discard");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let pool = session_pool(
        &format!("{name}, pg_catalog"),
        "CREATE TEMPORARY TABLE _sqlx_migrations (version bigint); \
         CREATE DOMAIN pg_temp.bytea AS pg_catalog.bytea CHECK (false); \
         CREATE TYPE pg_temp.text AS (decoy integer);",
    )
    .await;
    let migrated =
        PostgresGcraLimiter::new(pool.clone(), PostgresSchema::new(name.clone()).unwrap())
            .migrate()
            .await;
    let catalog_bytea: Option<bool> = sqlx::query_scalar(
        "SELECT a.atttypid = 'pg_catalog.bytea'::pg_catalog.regtype FROM pg_catalog.pg_attribute AS a \
         WHERE a.attrelid = pg_catalog.to_regclass(pg_catalog.concat(pg_catalog.quote_ident($1), \
         '.runlimit_gcra')) AND a.attname = 'subject_key'",
    )
    .bind(&name)
    .fetch_optional(&admin)
    .await
    .expect("read the subject key's column type");
    let history = holds(&admin, &name, "_sqlx_migrations").await;
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    migrated.expect("migrate despite the session's temporary objects");
    assert_eq!(catalog_bytea, Some(true), "the column has the catalog type");
    assert!(history, "the history is in the schema");
}

/// Takes `SQLx`'s migration lock on `pool`'s one session and returns that
/// session to the pool still holding it, as a borrower that failed between
/// its lock and its unlock would; returns the session's backend.
async fn leave_a_held_migration_lock(pool: &PgPool, database: &str) -> i32 {
    let mut session = pool.acquire().await.expect("borrow the pool's session");
    sqlx::query("SELECT pg_catalog.pg_advisory_lock($1)")
        .bind(sqlx_migration_lock_id(database))
        .execute(&mut *session)
        .await
        .expect("take SQLx's migration lock");
    sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *session)
        .await
        .expect("read the session's backend")
}

/// Whether backend `migrator` holds `SQLx`'s migration lock, read from another
/// thread while this single-threaded runtime is blocked, so a close left to a
/// background task here cannot run first.
fn migration_lock_held_by(database: &str, migrator: i32) -> bool {
    let bits = sqlx_migration_lock_id(database).cast_unsigned();
    let classid = u32::try_from(bits >> 32).expect("the high half fits");
    let objid = u32::try_from(bits & 0xFFFF_FFFF).expect("the low half fits");
    let url = std::env::var(TEST_DATABASE_URL).expect("RUNLIMIT_POSTGRES_TEST_DATABASE_URL");
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build the reader's runtime")
            .block_on(async move {
                let reader = PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&url)
                    .await
                    .expect("connect the lock reader");
                let held: bool = sqlx::query_scalar(
                    "SELECT pg_catalog.count(*) > 0 FROM pg_catalog.pg_locks \
                     WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
                     AND classid = $1::pg_catalog.oid AND objid = $2::pg_catalog.oid \
                     AND pid = $3",
                )
                .bind(i64::from(classid))
                .bind(i64::from(objid))
                .bind(migrator)
                .fetch_one(&reader)
                .await
                .expect("read SQLx's migration lock");
                reader.close().await;
                held
            })
    })
    .join()
    .expect("join the lock reader")
}

async fn database_name(admin: &PgPool) -> String {
    sqlx::query_scalar("SELECT pg_catalog.current_database()::pg_catalog.text")
        .fetch_one(admin)
        .await
        .expect("read the database name")
}

// SQLx's migration lock is released before `migrate` returns, not when the
// retired connection's close later runs on a background task, so a migrator
// elsewhere does not wait on a migration that already reported. Session
// advisory locks are reentrant, so this holds for a hold an earlier borrower
// left on the pooled session too.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_migration_releases_its_lock_before_returning() {
    let admin = admin_pool(1).await;
    let name = unique("rl_unlock");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let database = database_name(&admin).await;
    let pool = session_pool(&format!("{name}, pg_catalog"), "").await;
    let migrator = leave_a_held_migration_lock(&pool, &database).await;
    PostgresGcraLimiter::new(pool.clone(), PostgresSchema::new(name.clone()).unwrap())
        .migrate()
        .await
        .expect("migrate the GCRA history");
    let held = migration_lock_held_by(&database, migrator);
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    assert!(
        !held,
        "no hold of SQLx's migration lock survives once migrate returns"
    );
}

// A migration refused before it takes the lock releases an inherited hold
// too, rather than leaving it to the retired connection's close.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_refused_migration_releases_an_inherited_lock() {
    let admin = admin_pool(1).await;
    let database = database_name(&admin).await;
    let missing = unique("rl_unlock_missing");
    let pool = session_pool("pg_catalog", "").await;
    let migrator = leave_a_held_migration_lock(&pool, &database).await;
    let refused = PostgresGcraLimiter::new(pool.clone(), PostgresSchema::new(missing).unwrap())
        .migrate()
        .await;
    let held = migration_lock_held_by(&database, migrator);
    pool.close().await;
    assert!(
        matches!(
            refused,
            Err(MigrateError::InvalidSchema(SchemaPolicyError::Missing))
        ),
        "{refused:?}"
    );
    assert!(
        !held,
        "the inherited hold is released before migrate returns"
    );
}
