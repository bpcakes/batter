//! PostgreSQL's own check that every statement resolves where it runs.
//!
//! Each family's history migrates alone into an empty schema, and
//! PostgreSQL prepares the family's statements there, under the
//! `search_path` a limiter pins: it parses each one and resolves every name
//! as it would at run time, without running it.

use std::{
    collections::BTreeSet,
    str::FromStr as _,
    time::{SystemTime, UNIX_EPOCH},
};

use sqlx::{
    AssertSqlSafe, Executor as _, PgPool, SqlSafeStr,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use runlimit_core::Observer;

use crate::{
    PostgresSchema,
    base::{BundledHistory, PgLimiterBase},
    statements::{self, Statement},
};

/// Every published migration history; each installs alone.
const HISTORIES: [BundledHistory; 3] = [
    BundledHistory::FixedWindow,
    BundledHistory::Gcra,
    BundledHistory::Attempts,
];

/// The histories whose schema `statement` runs against: its family's, or
/// every one for the session statements all transactions share. The match is
/// exhaustive, so a new family names its history here.
const fn histories_of(statement: Statement) -> &'static [BundledHistory] {
    match statement {
        Statement::FixedWindow(_) => &[BundledHistory::FixedWindow],
        Statement::Gcra(_) => &[BundledHistory::Gcra],
        Statement::Attempts(_) => &[BundledHistory::Attempts],
        Statement::Session(_) => &HISTORIES,
    }
}

#[derive(Clone, Copy)]
enum HostAddressEnv {
    Absent,
    Present,
}

fn reject_ambient_hostaddr(env: HostAddressEnv) {
    assert!(
        matches!(env, HostAddressEnv::Absent),
        "unset PGHOSTADDR before running runlimit-postgres live tests"
    );
}

#[test]
fn ambient_pghostaddr_is_refused_before_live_statement_check() {
    reject_ambient_hostaddr(HostAddressEnv::Absent);
}

#[test]
#[should_panic(expected = "unset PGHOSTADDR before running runlimit-postgres live tests")]
fn present_pghostaddr_panics_before_live_statement_check() {
    reject_ambient_hostaddr(HostAddressEnv::Present);
}

// The live suites' `tests/support` fixture is an integration-test module,
// out of a unit test's reach, so this check provisions its own empty schema
// and connects with the path a limiter pins, verified on connect.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn postgres_resolves_every_statement_in_its_familys_schema() {
    let hostaddr_env = if std::env::var_os("PGHOSTADDR").is_some() {
        HostAddressEnv::Present
    } else {
        HostAddressEnv::Absent
    };
    reject_ambient_hostaddr(hostaddr_env);
    let url = std::env::var("RUNLIMIT_POSTGRES_TEST_DATABASE_URL")
        .expect("RUNLIMIT_POSTGRES_TEST_DATABASE_URL is required for ignored tests");
    let admin = PgPool::connect(&url)
        .await
        .expect("connect to the test database");
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_nanos();
    let inventory = statements::all();
    let mut findings = Findings::default();
    for history in HISTORIES {
        let schema = format!(
            "runlimit_prepare_{history:?}_{}_{started}",
            std::process::id()
        )
        .to_ascii_lowercase();
        administer(&admin, format!("CREATE SCHEMA {schema}")).await;
        // A setup failure is kept like a preparation failure, so the schema
        // is dropped before anything is reported.
        if let Err(failure) = check_history(&url, &schema, history, &inventory, &mut findings).await
        {
            findings
                .failures
                .push(format!("{history:?} setup: {failure}"));
        }
        administer(&admin, format!("DROP SCHEMA {schema} CASCADE")).await;
    }
    admin.close().await;
    assert!(
        findings.failures.is_empty(),
        "statements PostgreSQL cannot resolve:\n{:#?}",
        findings.failures
    );
    let all: BTreeSet<String> = inventory.into_iter().map(|(name, _)| name).collect();
    assert_eq!(
        findings.prepared, all,
        "every statement is prepared in some schema"
    );
}

/// What the check found: each statement prepared, and each failure.
#[derive(Default)]
struct Findings {
    prepared: BTreeSet<String>,
    failures: Vec<String>,
}

/// Connects inside the empty `schema`, checks `history` there, and closes
/// the connection whatever the check found.
async fn check_history(
    url: &str,
    schema: &str,
    history: BundledHistory,
    inventory: &[(String, Statement)],
    findings: &mut Findings,
) -> Result<(), String> {
    let pinned =
        PostgresSchema::new(schema).map_err(|error| format!("name the schema: {error}"))?;
    let options = PgConnectOptions::from_str(url)
        .map_err(|error| format!("parse the test database URL: {error}"))?
        .options([("search_path", pinned.search_path())]);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| format!("connect inside the schema: {error}"))?;
    let checked = prepare_history(&pool, &pinned, history, inventory, findings).await;
    pool.close().await;
    checked
}

/// Verifies the search path, migrates `history` and prepares each statement
/// that runs against it.
async fn prepare_history(
    pool: &PgPool,
    schema: &PostgresSchema,
    history: BundledHistory,
    inventory: &[(String, Statement)],
    findings: &mut Findings,
) -> Result<(), String> {
    let schemas = current_schemas(pool)
        .await
        .map_err(|error| format!("read the search path: {error}"))?;
    if schemas != ["pg_catalog", schema.name()] {
        return Err(format!("the connection searches {schemas:?}"));
    }
    PgLimiterBase::<dyn Observer>::new(pool.clone(), schema.clone())
        .migrate(history)
        .await
        .map_err(|error| format!("install the schema: {error}"))?;
    for (name, statement) in inventory {
        if histories_of(*statement).contains(&history) {
            if let Err(error) = prepare(pool, *statement).await {
                findings
                    .failures
                    .push(format!("{history:?} {name}: {error}"));
            }
            findings.prepared.insert(name.clone());
        }
    }
    Ok(())
}

/// Asks PostgreSQL to prepare `statement`, resolving every name in it.
#[expect(
    clippy::disallowed_methods,
    reason = "PostgreSQL prepares each closed-set statement"
)]
async fn prepare(pool: &PgPool, statement: Statement) -> Result<(), sqlx::Error> {
    let mut connection = pool.acquire().await?;
    connection
        .prepare(SqlSafeStr::into_sql_str(statement.sql()))
        .await
        .map(drop)
}

/// Creates or drops the schema one history migrates into.
#[expect(
    clippy::disallowed_methods,
    reason = "the live check administers its own schema"
)]
async fn administer(admin: &PgPool, sql: String) {
    sqlx::query(AssertSqlSafe(sql))
        .execute(admin)
        .await
        .expect("administer the check's schema");
}

/// The schemas `pool`'s connections search, implicit `pg_catalog` included.
#[expect(
    clippy::disallowed_methods,
    reason = "the live check verifies its search path"
)]
async fn current_schemas(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_catalog.current_schemas(true)")
        .fetch_one(pool)
        .await
}
