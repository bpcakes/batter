//! The cases that must fail closed before any work: a missing schema or
//! table, a role without `USAGE`, a schema `PUBLIC` may create in, a session
//! holding a temporary look-alike, a schema renamed or replaced while a
//! migration waits, a session's temporary objects during a migration, and
//! the low-level seam's pin and confirmation.

use super::*;

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_missing_schema_fails_closed() {
    let pool = admin_pool(1).await;
    let schema = PostgresSchema::new(unique("rl_missing")).unwrap();
    let fixed = PostgresLimiter::new(pool.clone(), schema.clone());
    let policy = fixed_window_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    assert!(matches!(
        fixed.check(&check).await,
        Err(CheckError::InvalidSchema(SchemaPolicyError::Missing))
    ));
    assert!(matches!(
        fixed.cleanup_expired(10).await,
        Err(MaintenanceError::InvalidSchema(SchemaPolicyError::Missing))
    ));
    assert!(matches!(
        fixed.migrate().await,
        Err(MigrateError::InvalidSchema(SchemaPolicyError::Missing))
    ));
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_schema_public_may_create_in_fails_closed() {
    let admin = admin_pool(2).await;
    let name = unique("rl_public_create");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    let gcra = PostgresGcraLimiter::new(admin.clone(), schema.clone()).with_config(config());
    gcra.migrate()
        .await
        .expect("migrate while PUBLIC cannot create");
    let policy = gcra_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));

    administer(&admin, format!("GRANT CREATE ON SCHEMA {name} TO PUBLIC")).await;
    assert!(matches!(
        gcra.check(&check).await,
        Err(CheckError::InvalidSchema(
            SchemaPolicyError::PublicCreateAllowed
        ))
    ));
    assert!(matches!(
        gcra.cleanup_expired(10).await,
        Err(MaintenanceError::InvalidSchema(
            SchemaPolicyError::PublicCreateAllowed
        ))
    ));
    assert!(matches!(
        gcra.migrate().await,
        Err(MigrateError::InvalidSchema(
            SchemaPolicyError::PublicCreateAllowed
        ))
    ));

    administer(
        &admin,
        format!("REVOKE CREATE ON SCHEMA {name} FROM PUBLIC"),
    )
    .await;
    assert!(
        gcra.check(&check)
            .await
            .expect("allowed after the revoke")
            .permits_request()
    );
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
}

// A superuser holds every privilege, so this case needs a role without USAGE
// and a login that may create it; it says so instead of failing in setup,
// and drops the role before asserting anything.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL with a login that may create roles"]
async fn a_role_without_usage_fails_closed() {
    let admin = admin_pool(2).await;
    let may_create_roles: bool = sqlx::query_scalar(
        "SELECT rolsuper OR rolcreaterole FROM pg_catalog.pg_roles WHERE rolname = current_user",
    )
    .fetch_one(&admin)
    .await
    .expect("read the login's role attributes");
    assert!(
        may_create_roles,
        "this case needs a test login that may create roles (superuser or CREATEROLE)"
    );
    let name = unique("rl_no_usage");
    let role = unique("rl_no_usage_role");
    // A CREATEROLE login gets ADMIN on the role but not SET, so grant it.
    administer(
        &admin,
        format!(
            "CREATE SCHEMA {name}; CREATE ROLE {role} NOLOGIN; \
             GRANT {role} TO CURRENT_USER WITH SET TRUE, INHERIT FALSE"
        ),
    )
    .await;
    let url = std::env::var(TEST_DATABASE_URL).expect("RUNLIMIT_POSTGRES_TEST_DATABASE_URL");
    let set_role = format!("SET ROLE {role}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _metadata| {
            let set_role = set_role.clone();
            Box::pin(async move {
                sqlx::raw_sql(AssertSqlSafe(set_role))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await;
    let outcomes = match pool {
        Ok(pool) => {
            let attempts = PostgresAttemptLimiter::new(
                pool.clone(),
                PostgresSchema::new(name.clone()).unwrap(),
            );
            let policy = attempt_policy();
            let subject = KeyHasher::new([7; 32])
                .unwrap()
                .hash_attempt_for(&policy, b"user");
            let admitted = attempts.admit(subject).await;
            let migrated = attempts.migrate().await;
            pool.close().await;
            Ok((admitted, migrated))
        }
        Err(error) => Err(error),
    };
    administer(
        &admin,
        format!("DROP SCHEMA {name} CASCADE; DROP ROLE {role}"),
    )
    .await;
    let (admitted, migrated) = outcomes.expect("connect as the role without USAGE");
    assert!(matches!(
        admitted,
        Err(CheckError::InvalidSchema(SchemaPolicyError::UsageDenied))
    ));
    assert!(matches!(
        migrated,
        Err(MigrateError::InvalidSchema(SchemaPolicyError::UsageDenied))
    ));
}

// Every permanent table exists, yet a check, cleanup or admission on a session
// holding a temporary look-alike is refused: refusing it, not only resolving
// the schema's table first, is what keeps a later drop or rename from falling
// through to session storage. `migrate` discards such objects instead, which
// `a_migration_discards_the_sessions_temporary_objects` covers.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_session_holding_a_temporary_look_alike_fails_closed() {
    let admin = admin_pool(2).await;
    let name = unique("rl_look_alike");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    let fixed = PostgresLimiter::new(admin.clone(), schema.clone());
    let attempts = PostgresAttemptLimiter::new(admin.clone(), schema.clone());
    fixed
        .migrate()
        .await
        .expect("migrate the fixed-window history");
    attempts
        .migrate()
        .await
        .expect("migrate the attempt history");

    let pool = session_pool(&format!("{name}, pg_catalog"), &look_alikes()).await;
    let fixed = PostgresLimiter::new(pool.clone(), schema.clone());
    let attempts = PostgresAttemptLimiter::new(pool.clone(), schema);
    let policy = fixed_window_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    let refused = SchemaPolicyError::TemporaryLookAlike;
    assert!(matches!(fixed.check(&check).await, Err(CheckError::InvalidSchema(e)) if e == refused));
    assert!(matches!(
        fixed.cleanup_expired(10).await,
        Err(MaintenanceError::InvalidSchema(e)) if e == refused
    ));
    let attempt_policy = attempt_policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&attempt_policy, b"user");
    assert!(matches!(
        attempts.admit(subject).await,
        Err(CheckError::InvalidSchema(e)) if e == refused
    ));
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
}

// Without a look-alike, a table missing from the schema fails as PostgreSQL
// reports it, and consumes nothing.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_missing_table_fails_closed() {
    let admin = admin_pool(1).await;
    let name = unique("rl_unmigrated");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    PostgresGcraLimiter::new(admin.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate only the GCRA history");
    let fixed = PostgresLimiter::new(admin.clone(), schema);
    let policy = fixed_window_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    let error = fixed.check(&check).await.expect_err("the table is missing");
    assert!(
        matches!(error, CheckError::DefinitelyNotConsumed(_)),
        "{error}"
    );
    assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
}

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

// A low-level caller confirms its pin after its own SQL; changing the path or
// creating a temporary look-alike after `pin_in` is rejected, not repaired.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn confirm_in_rejects_drift_after_pin_in() {
    let admin = admin_pool(1).await;
    let name = unique("rl_confirm");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    PostgresAttemptLimiter::new(admin.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate the attempt history");
    let mut outcomes = Vec::new();
    for drift in [
        "SET LOCAL search_path = public",
        "CREATE TEMPORARY TABLE runlimit_attempts (decoy integer)",
    ] {
        let mut transaction = admin.begin().await.expect("begin the caller's transaction");
        let pin = low_level::pin_in(&mut *transaction, &schema)
            .await
            .expect("pin the caller's transaction");
        let before = low_level::confirm_in(&mut *transaction, &pin).await;
        sqlx::raw_sql(AssertSqlSafe(drift))
            .execute(&mut *transaction)
            .await
            .expect("the caller's own SQL");
        let after = low_level::confirm_in(&mut *transaction, &pin).await;
        transaction.rollback().await.expect("roll back");
        outcomes.push((drift, before, after));
    }
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    for (drift, before, after) in outcomes {
        assert!(before.is_ok(), "an undisturbed pin is confirmed");
        assert!(after.is_err(), "`{drift}` after pin_in is rejected");
    }
}

// The low-level seam's caller gets the same refusal from `pin_in`.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn pin_in_refuses_a_schema_public_may_create_in() {
    let admin = admin_pool(1).await;
    let name = unique("rl_pin_in");
    administer(
        &admin,
        format!("CREATE SCHEMA {name}; GRANT CREATE ON SCHEMA {name} TO PUBLIC"),
    )
    .await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    let mut transaction = admin.begin().await.expect("begin the caller's transaction");
    let refused = low_level::pin_in(&mut *transaction, &schema).await;
    transaction.rollback().await.expect("roll back");
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    let source = match refused {
        Err(sqlx::Error::Configuration(source)) => source,
        other => panic!("expected a configuration error, got {other:?}"),
    };
    assert_eq!(
        source.downcast_ref::<SchemaPolicyError>(),
        Some(&SchemaPolicyError::PublicCreateAllowed)
    );
}

// A trigger the application installs on a limiter table can change the
// transaction's path while a native statement runs; every later statement's
// timeout refresh confirms the pin, so admission fails instead of writing to
// another schema's compatible table.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_trigger_that_changes_the_path_fails_the_transaction() {
    let admin = admin_pool(1).await;
    let name = unique("rl_trigger");
    let decoy = format!("{name}_decoy");
    administer(
        &admin,
        format!("CREATE SCHEMA {name}; CREATE SCHEMA {decoy}"),
    )
    .await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    let attempts = PostgresAttemptLimiter::new(admin.clone(), schema).with_config(config());
    attempts
        .migrate()
        .await
        .expect("migrate the attempt history");
    administer(
        &admin,
        format!(
            "CREATE TABLE {decoy}.runlimit_attempts (LIKE {name}.runlimit_attempts INCLUDING ALL);
             CREATE FUNCTION {name}.repath() RETURNS trigger LANGUAGE plpgsql AS $repath$
             BEGIN
                 PERFORM pg_catalog.set_config('search_path', '{decoy}, pg_temp', true);
                 RETURN NULL;
             END $repath$;
             CREATE TRIGGER repath AFTER DELETE ON {name}.runlimit_attempts
             FOR EACH STATEMENT EXECUTE FUNCTION {name}.repath();"
        ),
    )
    .await;
    let policy = attempt_policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let admitted = attempts.admit(subject).await;
    let count_decoy = format!("SELECT pg_catalog.count(*) FROM {decoy}.runlimit_attempts");
    let decoy_rows: i64 = sqlx::query_scalar(AssertSqlSafe(count_decoy))
        .fetch_one(&admin)
        .await
        .expect("count the decoy's rows");
    administer(
        &admin,
        format!("DROP SCHEMA {name} CASCADE; DROP SCHEMA {decoy} CASCADE"),
    )
    .await;
    let error = admitted.expect_err("a changed path fails the admission");
    assert!(matches!(error, CheckError::StorageInvariant(_)), "{error}");
    assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(decoy_rows, 0, "nothing was written to the decoy schema");
}

// A trigger can also create a temporary look-alike without touching the
// path; the next refresh refuses it, the transaction rolls back with it, and
// the one pooled session stays usable once the trigger is gone.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_trigger_that_creates_a_look_alike_fails_only_its_transaction() {
    let admin = admin_pool(1).await;
    let name = unique("rl_trigger_temp");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    let attempts = PostgresAttemptLimiter::new(admin.clone(), schema).with_config(config());
    attempts
        .migrate()
        .await
        .expect("migrate the attempt history");
    administer(
        &admin,
        format!(
            "CREATE FUNCTION {name}.shadow() RETURNS trigger LANGUAGE plpgsql AS $shadow$
             BEGIN
                 CREATE TEMPORARY TABLE IF NOT EXISTS runlimit_attempts (decoy integer);
                 RETURN NULL;
             END $shadow$;
             CREATE TRIGGER shadow AFTER DELETE ON {name}.runlimit_attempts
             FOR EACH STATEMENT EXECUTE FUNCTION {name}.shadow();"
        ),
    )
    .await;
    let policy = attempt_policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let refused = attempts.admit(subject).await;
    administer(
        &admin,
        format!("DROP TRIGGER shadow ON {name}.runlimit_attempts"),
    )
    .await;
    let afterwards = attempts.admit(subject).await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    assert!(
        matches!(
            refused,
            Err(CheckError::InvalidSchema(
                SchemaPolicyError::TemporaryLookAlike
            ))
        ),
        "the refresh refuses the trigger's look-alike: {refused:?}"
    );
    assert!(
        matches!(afterwards, Ok(AttemptAdmission::Admitted(_))),
        "the rolled-back look-alike left the session usable: {afterwards:?}"
    );
}

// A look-alike an earlier borrower left on a pooled session survives a
// transaction's rollback, so the refusing operation retires that session and
// the next one gets a fresh session.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_session_left_with_a_look_alike_is_retired() {
    let admin = admin_pool(1).await;
    let name = unique("rl_retired");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    PostgresLimiter::new(admin.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate the fixed-window history");
    let pool = session_pool(&format!("{name}, pg_catalog"), "").await;
    sqlx::raw_sql("CREATE TEMPORARY TABLE runlimit_fixed_windows (decoy integer)")
        .execute(&pool)
        .await
        .expect("an earlier borrower leaves a look-alike");
    let fixed = PostgresLimiter::new(pool.clone(), schema).with_config(config());
    let policy = fixed_window_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    let refused = fixed.check(&check).await;
    let next = fixed.check(&check).await;
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    assert!(
        matches!(
            refused,
            Err(CheckError::InvalidSchema(
                SchemaPolicyError::TemporaryLookAlike
            ))
        ),
        "{refused:?}"
    );
    assert!(
        next.expect("the next check gets a fresh session")
            .permits_request(),
        "the retired session's look-alike is gone"
    );
}

/// The stored attempt columns, the generated capacity shard aside.
const COPIED: &str = "config_fingerprint, subject_key, capacity_slot, failures, \
    last_failure_ms, retry_at_ms, quiet_ms, lease_until_ms, lease_token";

// Two attempt limiters may share a pool and use different schemas; a receipt
// names the schema that issued it, so the other limiter reports it stale and
// the issuing schema's lease stays live.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_receipt_is_completed_only_in_its_own_schema() {
    let admin = admin_pool(2).await;
    let issuing = unique("rl_issuing");
    let other = unique("rl_other");
    administer(
        &admin,
        format!("CREATE SCHEMA {issuing}; CREATE SCHEMA {other}"),
    )
    .await;
    let first =
        PostgresAttemptLimiter::new(admin.clone(), PostgresSchema::new(issuing.clone()).unwrap());
    let second =
        PostgresAttemptLimiter::new(admin.clone(), PostgresSchema::new(other.clone()).unwrap());
    first.migrate().await.expect("migrate the issuing schema");
    second.migrate().await.expect("migrate the other schema");
    let policy = attempt_policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let AttemptAdmission::Admitted(receipt) = first.admit(subject).await.expect("admit") else {
        panic!("the first attempt is admitted");
    };
    // The other schema holds a copy of the live reservation, so only the
    // receipt's own schema tells the two stores apart.
    administer(
        &admin,
        format!(
            "INSERT INTO {other}.runlimit_attempts ({COPIED}) \
             SELECT {COPIED} FROM {issuing}.runlimit_attempts"
        ),
    )
    .await;
    let elsewhere = second.complete(receipt, AttemptOutcome::Success).await;
    let still_leased = first.admit(subject).await;
    administer(
        &admin,
        format!("DROP SCHEMA {issuing} CASCADE; DROP SCHEMA {other} CASCADE"),
    )
    .await;
    assert!(
        matches!(elsewhere, Ok(AttemptCompletionResult::Stale)),
        "{elsewhere:?}"
    );
    assert!(
        matches!(still_leased, Ok(AttemptAdmission::Denied(_))),
        "the issuing schema's lease is untouched: {still_leased:?}"
    );
}
