//! The cases that must fail closed before any work: a missing schema or
//! table, a role without `USAGE`, a schema `PUBLIC` may create in, a session
//! holding a temporary look-alike, a schema renamed while a migration waits,
//! and the low-level seam's own check.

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
    administer(
        &admin,
        format!("CREATE SCHEMA {name}; CREATE ROLE {role} NOLOGIN"),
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

// Every permanent table exists, yet a session holding a temporary look-alike
// is refused: refusing it, not only resolving the schema's table first, is
// what keeps a later drop or rename from falling through to session storage.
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
    assert!(matches!(fixed.migrate().await, Err(MigrateError::InvalidSchema(e)) if e == refused));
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

// If the schema is renamed while `migrate` waits for SQLx's lock, the
// migration's session has no schema to create objects in, so it fails
// rather than creating its tables and history in `pg_temp`, which an
// unrelated temporary table on the session makes available.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_schema_renamed_during_migration_fails_it() {
    let admin = admin_pool(2).await;
    let name = unique("rl_renamed");
    let moved = format!("{name}_moved");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let database: String = sqlx::query_scalar("SELECT pg_catalog.current_database()::text")
        .fetch_one(&admin)
        .await
        .expect("read the database name");
    let lock = sqlx_migration_lock_id(&database);
    let mut holder = admin.acquire().await.expect("hold one admin session");
    sqlx::query("SELECT pg_catalog.pg_advisory_lock($1)")
        .bind(lock)
        .execute(&mut *holder)
        .await
        .expect("take SQLx's migration lock first");

    let pool = hostile_pool(&format!("{name}, pg_catalog")).await;
    let limiter =
        PostgresAttemptLimiter::new(pool.clone(), PostgresSchema::new(name.clone()).unwrap());
    let migration = tokio::spawn(async move { limiter.migrate().await });
    let mut waiting = false;
    for _ in 0..100 {
        let waiters: i64 = sqlx::query_scalar(
            "SELECT pg_catalog.count(*) FROM pg_catalog.pg_locks \
             WHERE locktype = 'advisory' AND NOT granted",
        )
        .fetch_one(&admin)
        .await
        .expect("read waiting advisory locks");
        if waiters > 0 {
            waiting = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    administer(&admin, format!("ALTER SCHEMA {name} RENAME TO {moved}")).await;
    sqlx::query("SELECT pg_catalog.pg_advisory_unlock($1)")
        .bind(lock)
        .execute(&mut *holder)
        .await
        .expect("release SQLx's migration lock");
    drop(holder);
    let result = migration.await.expect("join the migration");
    let installed: bool = sqlx::query_scalar(
        "SELECT pg_catalog.to_regclass(pg_catalog.concat($1::text, '.runlimit_attempts')) IS NOT NULL",
    )
    .bind(&moved)
    .fetch_one(&admin)
    .await
    .expect("look for the attempt table");
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {moved} CASCADE")).await;
    assert!(waiting, "the migration waited for SQLx's lock");
    assert!(
        result.is_err(),
        "a migration whose schema vanished must fail"
    );
    assert!(!installed, "nothing was installed in the renamed schema");
}

// SQLx reads and writes its history table by name, so a migration refuses a
// session holding a temporary look-alike of it; checks, which never name it,
// still run.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_temporary_migration_history_look_alike_fails_migration() {
    let admin = admin_pool(1).await;
    let name = unique("rl_history_look_alike");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    PostgresGcraLimiter::new(admin.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate the GCRA history");
    let pool = session_pool(
        &format!("{name}, pg_catalog"),
        "CREATE TEMPORARY TABLE _sqlx_migrations (version bigint);",
    )
    .await;
    let gcra = PostgresGcraLimiter::new(pool.clone(), schema);
    assert!(matches!(
        gcra.migrate().await,
        Err(MigrateError::InvalidSchema(
            SchemaPolicyError::TemporaryLookAlike
        ))
    ));
    let policy = gcra_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    assert!(
        gcra.check(&check)
            .await
            .expect("checks still run")
            .permits_request()
    );
    pool.close().await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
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
