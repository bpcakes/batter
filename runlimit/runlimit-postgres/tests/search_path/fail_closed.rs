//! The cases that must fail closed, committing nothing: a missing schema or
//! table, a role without `USAGE`, a schema `PUBLIC` may create in, a session
//! holding a temporary look-alike, triggers that change the path or create a
//! look-alike, a receipt presented to another schema, and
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
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let mut receipts = Vec::new();
    for label in [&b"completed"[..], b"claimed", b"low-level"] {
        let AttemptAdmission::Admitted(receipt) = first
            .admit(hasher.hash_attempt_for(&policy, label))
            .await
            .expect("admit")
        else {
            panic!("a new subject is admitted");
        };
        receipts.push(receipt);
    }
    // The other schema holds a copy of each live reservation, so only the
    // receipt's own schema tells the two stores apart.
    administer(
        &admin,
        format!(
            "INSERT INTO {other}.runlimit_attempts ({COPIED}) \
             SELECT {COPIED} FROM {issuing}.runlimit_attempts"
        ),
    )
    .await;
    let low_level_receipt = receipts.pop().expect("three receipts");
    let claimed_receipt = receipts.pop().expect("three receipts");
    let completed_receipt = receipts.pop().expect("three receipts");
    let elsewhere = second
        .complete(completed_receipt, AttemptOutcome::Success)
        .await;
    // The low-level seam, pinned to the other schema, matches no row either.
    let mut transaction = admin.begin().await.expect("begin the caller's transaction");
    let _pin = low_level::pin_in(
        &mut *transaction,
        &PostgresSchema::new(other.clone()).unwrap(),
    )
    .await
    .expect("pin the other schema");
    let claimed = low_level::claim_in(&mut *transaction, claimed_receipt).await;
    let completed = low_level::complete_in(
        &mut *transaction,
        low_level_receipt,
        AttemptOutcome::Success,
    )
    .await;
    transaction
        .commit()
        .await
        .expect("commit the caller's transaction");
    let still_leased = first
        .admit(hasher.hash_attempt_for(&policy, b"completed"))
        .await;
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
        matches!(claimed, Ok(PgAttemptClaimResult::Stale)),
        "claim_in under another schema's pin: {claimed:?}"
    );
    assert!(
        matches!(completed, Ok(StagedAttemptCompletion::Stale)),
        "complete_in under another schema's pin: {completed:?}"
    );
    assert!(
        matches!(still_leased, Ok(AttemptAdmission::Denied(_))),
        "the issuing schema's lease is untouched: {still_leased:?}"
    );
}
