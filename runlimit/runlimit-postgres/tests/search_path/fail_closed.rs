//! The cases that must fail closed, committing nothing: a missing schema, a
//! role without `USAGE`, a schema `PUBLIC` may create in, and a table missing
//! from the limiter's schema while another schema on the caller's path holds
//! one.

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

// A table missing from the limiter's schema fails as PostgreSQL reports it and
// consumes nothing, even though another ordinary schema on the session's own
// path holds a complete fixed-window history the check could have used.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_missing_table_fails_closed_despite_a_decoy_on_the_path() {
    let admin = admin_pool(1).await;
    let name = unique("rl_unmigrated");
    let decoy = unique("rl_decoy");
    administer(
        &admin,
        format!("CREATE SCHEMA {name}; CREATE SCHEMA {decoy}"),
    )
    .await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    PostgresGcraLimiter::new(admin.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate only the GCRA history");
    PostgresLimiter::new(admin.clone(), PostgresSchema::new(decoy.clone()).unwrap())
        .migrate()
        .await
        .expect("migrate the decoy's fixed-window history");
    let pool = session_pool(&format!("{decoy}, pg_catalog"), "").await;
    let fixed = PostgresLimiter::new(pool.clone(), schema);
    let policy = fixed_window_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    let error = fixed.check(&check).await.expect_err("the table is missing");
    pool.close().await;
    let decoy_rows: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT pg_catalog.count(*) FROM {decoy}.runlimit_fixed_windows"
    )))
    .fetch_one(&admin)
    .await
    .expect("count the decoy's rows");
    administer(
        &admin,
        format!("DROP SCHEMA {name} CASCADE; DROP SCHEMA {decoy} CASCADE"),
    )
    .await;
    assert!(
        matches!(error, CheckError::DefinitelyNotConsumed(_)),
        "{error}"
    );
    assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
    assert_eq!(decoy_rows, 0, "the decoy schema's table is never written");
}
