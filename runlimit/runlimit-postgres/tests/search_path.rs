//! Live coverage of the `search_path` every limiter pins.
//!
//! A hostile schema sits ahead of `pg_catalog` on the pool's own
//! `search_path`. It holds a same-signature or better-matching overload of
//! every catalog function and operator the limiters' SQL uses, domains and
//! tables named like the ones it uses, and each session also holds temporary
//! tables named like the limiter's. Every hostile function and operator
//! raises, so any statement that resolved one fails. Each limiter operation, including
//! `migrate` and the low-level attempt seam under a caller-pinned
//! transaction, must still decide correctly and leave the session's own path
//! as it was. The limiter's schema has a name that needs quoting.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests provision and inspect database state with their own SQL"
)]

mod support;

use std::{
    fmt::Write as _,
    process,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use runlimit_core::{
    Check, ConsumptionStatus, FixedWindowPolicy, GcraPolicy, KeyHasher, PolicyId, QuotaPeriod,
    ScopeId,
    attempts::{
        AttemptAdmission, AttemptCompletionResult, AttemptOutcome, AttemptPolicy,
        StagedAttemptCompletion,
    },
};
use runlimit_postgres::{
    CheckError, MaintenanceError, MigrateError, PostgresConfig, PostgresGcraLimiter,
    PostgresLimiter, PostgresSchema, SchemaPolicyError,
    attempts::{PgAttemptClaimResult, PostgresAttemptLimiter, low_level},
};
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use support::{TEST_DATABASE_URL, admin_pool, key_in_capacity_shard};

/// A name unique to this test run, within PostgreSQL's 63-byte limit.
fn unique(label: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_nanos();
    format!("{label}_{}_{}", process::id(), nanos % 1_000_000_000_000)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn administer(admin: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(admin)
        .await
        .expect("administer the test schemas");
}

/// The hostile objects: each function raises, naming itself.
///
/// Functions cover every catalog function the limiters' SQL calls, at the
/// argument types it passes, so each would beat or tie the catalog's on the
/// caller's path. Operators cover comparison, arithmetic and concatenation
/// over every type the statements compare or compute with, same-typed and
/// mixed, so whichever the SQL uses has a hostile twin.
fn hostile_objects(hostile: &str) -> String {
    let functions = [
        ("set_config", "text, text, boolean", "text"),
        ("pg_advisory_xact_lock", "bigint", "void"),
        ("pg_advisory_xact_lock", "integer, integer", "void"),
        ("unnest", "bytea[]", "SETOF bytea"),
        ("unnest", "text[]", "SETOF text"),
        ("unnest", "bigint[]", "SETOF bigint"),
        ("unnest", "smallint[]", "SETOF smallint"),
        ("unnest", "interval[]", "SETOF interval"),
        ("cardinality", "bigint[]", "integer"),
        ("cardinality", "bytea[]", "integer"),
        ("clock_timestamp", "", "timestamptz"),
        ("floor", "numeric", "numeric"),
        ("generate_series", "integer, integer", "SETOF integer"),
        ("generate_series", "bigint, bigint", "SETOF bigint"),
        ("gen_random_uuid", "", "uuid"),
        ("pg_current_xact_id", "", "xid8"),
        ("to_regnamespace", "text", "regnamespace"),
        ("to_regclass", "text", "regclass"),
        ("concat", "text, text, text", "text"),
        ("has_schema_privilege", "oid, text", "boolean"),
        ("has_schema_privilege", "name, oid, text", "boolean"),
        ("current_setting", "text", "text"),
    ];
    let mut sql = format!("CREATE SCHEMA {hostile};\n");
    for (name, arguments, returns) in functions {
        writeln!(
            sql,
            "CREATE FUNCTION {hostile}.{name}({arguments}) RETURNS {returns} \
             LANGUAGE plpgsql AS $hostile$ BEGIN RAISE EXCEPTION 'hostile {name}({arguments}) ran'; \
             END $hostile$;"
        )
        .expect("write to a String");
    }
    // Aggregates: `count(*)`, and `min` over the free-slot series.
    writeln!(
        sql,
        "CREATE FUNCTION {hostile}.step(bigint) RETURNS bigint LANGUAGE plpgsql AS \
         $hostile$ BEGIN RAISE EXCEPTION 'hostile aggregate ran'; END $hostile$;
         CREATE FUNCTION {hostile}.step(integer, integer) RETURNS integer LANGUAGE plpgsql AS \
         $hostile$ BEGIN RAISE EXCEPTION 'hostile aggregate ran'; END $hostile$;
         CREATE AGGREGATE {hostile}.count(*) (SFUNC = {hostile}.step, STYPE = bigint);
         CREATE AGGREGATE {hostile}.min(integer) (SFUNC = {hostile}.step, STYPE = integer);"
    )
    .expect("write to a String");
    for (index, (operator, left, right)) in hostile_operators().iter().enumerate() {
        // `%` is a placeholder in a RAISE message.
        let shown = operator.replace('%', "%%");
        writeln!(
            sql,
            "CREATE FUNCTION {hostile}.operator_{index}({left}, {right}) RETURNS boolean \
             LANGUAGE plpgsql AS $hostile$ BEGIN \
             RAISE EXCEPTION 'hostile {left} {shown} {right} ran'; END $hostile$;
             CREATE OPERATOR {hostile}.{operator} (LEFTARG = {left}, RIGHTARG = {right}, \
             FUNCTION = {hostile}.operator_{index});"
        )
        .expect("write to a String");
    }
    for domain in ["bytea", "text", "timestamptz"] {
        writeln!(
            sql,
            "CREATE DOMAIN {hostile}.{domain} AS pg_catalog.{domain} CHECK (false);"
        )
        .expect("write to a String");
    }
    for table in LIMITER_TABLES {
        writeln!(sql, "CREATE TABLE {hostile}.{table} (decoy integer);")
            .expect("write to a String");
    }
    sql
}

/// Comparison operators over every type the statements use, same-typed and
/// mixed; arithmetic over the numeric ones and the mixed pairs; and
/// concatenation.
fn hostile_operators() -> Vec<(&'static str, &'static str, &'static str)> {
    let types = [
        "bigint",
        "integer",
        "smallint",
        "numeric",
        "bytea",
        "text",
        "timestamptz",
        "interval",
        "boolean",
        "uuid",
    ];
    let mixed = [
        ("bigint", "integer"),
        ("integer", "bigint"),
        ("smallint", "integer"),
        ("integer", "smallint"),
        ("numeric", "integer"),
        ("numeric", "bigint"),
        ("timestamptz", "interval"),
        ("name", "text"),
    ];
    let mut operators = Vec::new();
    for ty in types {
        for operator in ["=", "<>", "<", "<=", ">", ">="] {
            operators.push((operator, ty, ty));
        }
    }
    for (left, right) in mixed {
        for operator in ["=", "<>", "<", "<=", ">", ">=", "+", "-", "*"] {
            operators.push((operator, left, right));
        }
    }
    for ty in ["bigint", "integer", "smallint", "numeric"] {
        for operator in ["+", "-", "*", "/", "%"] {
            operators.push((operator, ty, ty));
        }
    }
    for ty in ["text", "bytea"] {
        operators.push(("||", ty, ty));
    }
    operators
}

const LIMITER_TABLES: [&str; 5] = [
    "runlimit_fixed_windows",
    "runlimit_capacity_shards",
    "runlimit_gcra",
    "runlimit_gcra_shards",
    "runlimit_attempts",
];

/// A one-connection pool whose sessions search `path` and run `setup`, as an
/// application's sessions might.
async fn session_pool(path: &str, setup: &str) -> PgPool {
    let url = std::env::var(TEST_DATABASE_URL).expect("RUNLIMIT_POSTGRES_TEST_DATABASE_URL");
    let setup = format!("SET search_path = {path};\n{setup}");
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _metadata| {
            let setup = setup.clone();
            Box::pin(async move {
                sqlx::raw_sql(AssertSqlSafe(setup))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect the session pool")
}

/// Sessions that search `hostile` ahead of `pg_catalog` and the limiter's
/// schema, and hold an unrelated temporary table of the application's own,
/// which must not stop the limiter.
async fn hostile_pool(path: &str) -> PgPool {
    session_pool(
        path,
        "CREATE TEMPORARY TABLE application_scratch (note text);",
    )
    .await
}

/// Sessions that hold a temporary look-alike of every limiter table.
fn look_alikes() -> String {
    let mut setup = String::new();
    for table in LIMITER_TABLES {
        writeln!(setup, "CREATE TEMPORARY TABLE {table} (decoy integer);")
            .expect("write to a String");
    }
    setup
}

async fn session_path(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(pool)
        .await
        .expect("read the session's search_path")
}

fn config() -> PostgresConfig {
    PostgresConfig::new()
        .with_operation_timeout(Duration::from_secs(10))
        .expect("test timeout is valid")
}

fn fixed_window_policy() -> FixedWindowPolicy {
    FixedWindowPolicy::new(
        PolicyId::new(unique("search_path.fixed")).unwrap(),
        ScopeId::new("subject").unwrap(),
        1,
        Duration::from_secs(3600),
    )
    .unwrap()
}

fn gcra_policy() -> GcraPolicy {
    GcraPolicy::new(
        PolicyId::new(unique("search_path.gcra")).unwrap(),
        ScopeId::new("subject").unwrap(),
        1,
        Duration::from_secs(3600),
        1,
    )
    .unwrap()
}

fn attempt_policy() -> AttemptPolicy {
    let period = |millis| QuotaPeriod::new(Duration::from_millis(millis)).unwrap();
    AttemptPolicy::new(
        PolicyId::new(unique("search_path.attempt")).unwrap(),
        ScopeId::new("identifier").unwrap(),
        // A failure's delay outlasts the test, so a repeat admit is denied.
        period(60_000),
        period(120_000),
        period(600_000),
        period(30_000),
    )
    .unwrap()
}

/// Runs every limiter operation through `pool`, checking each decision and
/// that the session's own `search_path` survives it.
async fn exercise_every_operation(pool: &PgPool, schema: &PostgresSchema, path: &str) {
    PostgresLimiter::new(pool.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate the fixed-window history");
    PostgresGcraLimiter::new(pool.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate the GCRA history");
    PostgresAttemptLimiter::new(pool.clone(), schema.clone())
        .migrate()
        .await
        .expect("migrate the attempt history");
    assert_eq!(session_path(pool).await, path, "migrations leave the path");
    fixed_window_operations(pool, schema).await;
    assert_eq!(
        session_path(pool).await,
        path,
        "fixed-window operations leave the path"
    );
    gcra_operations(pool, schema).await;
    assert_eq!(
        session_path(pool).await,
        path,
        "GCRA operations leave the path"
    );
    attempt_operations(pool, schema).await;
    assert_eq!(
        session_path(pool).await,
        path,
        "attempt operations leave the path"
    );
}

async fn fixed_window_operations(pool: &PgPool, schema: &PostgresSchema) {
    let fixed = PostgresLimiter::new(pool.clone(), schema.clone()).with_config(config());
    let policy = fixed_window_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 1, 1).bind(&policy));
    assert!(
        fixed
            .check(&check)
            .await
            .expect("allowed check")
            .permits_request()
    );
    assert!(
        !fixed
            .check(&check)
            .await
            .expect("denied check")
            .permits_request()
    );
    let batch = [Check::new(
        key_in_capacity_shard(&policy, 2, 2).bind(&policy),
    )];
    assert!(
        fixed
            .check_all(&batch)
            .await
            .expect("batch check")
            .permits_request()
    );
    fixed
        .cleanup_expired(10)
        .await
        .expect("fixed-window cleanup");
}

async fn gcra_operations(pool: &PgPool, schema: &PostgresSchema) {
    let gcra = PostgresGcraLimiter::new(pool.clone(), schema.clone()).with_config(config());
    let policy = gcra_policy();
    let check = Check::new(key_in_capacity_shard(&policy, 3, 3).bind(&policy));
    assert!(
        gcra.check(&check)
            .await
            .expect("allowed GCRA check")
            .permits_request()
    );
    assert!(
        !gcra
            .check(&check)
            .await
            .expect("denied GCRA check")
            .permits_request()
    );
    gcra.cleanup_expired(10).await.expect("GCRA cleanup");
}

async fn attempt_operations(pool: &PgPool, schema: &PostgresSchema) {
    let attempts = PostgresAttemptLimiter::new(pool.clone(), schema.clone()).with_config(config());
    let policy = attempt_policy();
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let subject = hasher.hash_attempt_for(&policy, b"user");
    let AttemptAdmission::Admitted(receipt) = attempts.admit(subject).await.expect("admit") else {
        panic!("the first attempt is admitted");
    };
    assert!(matches!(
        attempts
            .complete(receipt, AttemptOutcome::Failure)
            .await
            .expect("complete"),
        AttemptCompletionResult::Applied(_)
    ));
    assert!(matches!(
        attempts
            .admit(subject)
            .await
            .expect("admit within the delay"),
        AttemptAdmission::Denied(_)
    ));
    // The low-level seam's caller owns the transaction and pins its path.
    for (label, claimed) in [(&b"completed"[..], false), (&b"claimed"[..], true)] {
        let subject = hasher.hash_attempt_for(&policy, label);
        let AttemptAdmission::Admitted(receipt) = attempts.admit(subject).await.expect("admit")
        else {
            panic!("a new subject is admitted");
        };
        let mut transaction = pool.begin().await.expect("begin the caller's transaction");
        sqlx::query("SELECT pg_catalog.set_config('search_path', $1, true)")
            .bind(format!("{}, pg_temp", quote(schema.name())))
            .execute(&mut *transaction)
            .await
            .expect("the caller pins its transaction");
        let staged = if claimed {
            let PgAttemptClaimResult::Claimed(claim) =
                low_level::claim_in(&mut *transaction, receipt)
                    .await
                    .expect("claim")
            else {
                panic!("a live receipt is claimed");
            };
            low_level::finish_in(&mut *transaction, claim, AttemptOutcome::Success).await
        } else {
            low_level::complete_in(&mut *transaction, receipt, AttemptOutcome::Success).await
        };
        assert!(
            matches!(
                staged.expect("stage through the low-level seam"),
                StagedAttemptCompletion::Applied(_)
            ),
            "the low-level seam applies a live receipt"
        );
        transaction
            .commit()
            .await
            .expect("commit the caller's transaction");
    }
}

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn hostile_objects_on_the_callers_path_never_resolve() {
    let admin = admin_pool(2).await;
    let hostile = unique("rl_hostile");
    let limiter_schema = format!("{} \"q\", $user", unique("rl pinned"));
    administer(&admin, hostile_objects(&hostile)).await;
    administer(&admin, format!("CREATE SCHEMA {}", quote(&limiter_schema))).await;
    let path = format!("{hostile}, pg_catalog, {}", quote(&limiter_schema));
    let pool = hostile_pool(&path).await;
    let schema = PostgresSchema::new(limiter_schema.clone()).expect("a valid schema name");

    exercise_every_operation(&pool, &schema, &path).await;

    pool.close().await;
    administer(
        &admin,
        format!(
            "DROP SCHEMA {} CASCADE; DROP SCHEMA {hostile} CASCADE",
            quote(&limiter_schema)
        ),
    )
    .await;
}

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

#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_role_without_usage_fails_closed() {
    let admin = admin_pool(2).await;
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
        .await
        .expect("connect as the role without USAGE");
    let attempts =
        PostgresAttemptLimiter::new(pool.clone(), PostgresSchema::new(name.clone()).unwrap());
    let policy = attempt_policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    assert!(matches!(
        attempts.admit(subject).await,
        Err(CheckError::InvalidSchema(SchemaPolicyError::UsageDenied))
    ));
    assert!(matches!(
        attempts.migrate().await,
        Err(MigrateError::InvalidSchema(SchemaPolicyError::UsageDenied))
    ));
    pool.close().await;
    administer(
        &admin,
        format!("DROP SCHEMA {name} CASCADE; DROP ROLE {role}"),
    )
    .await;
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
