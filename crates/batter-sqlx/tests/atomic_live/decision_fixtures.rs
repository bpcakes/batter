//! The case schema fixture (the parent module) tested on its own, one boundary
//! statement per case:
//! - teardown follows a body that fails, by returning an error or panicking;
//! - a statement the fixture gives up on fails the case with the budget error,
//!   and nothing it created remains;
//! - a CREATE SCHEMA the fixture gives up on leaves nothing behind, whether it
//!   commits later or never does;
//! - a teardown failure is kept with the body's result.
//!
//! The cases match typed results, so which step failed, and with what, is
//! checked directly, and a mismatch keeps every step's own result. Three cases
//! run the runner's steps (body, pool close, removal). The CREATE SCHEMA case
//! drives the schema itself, because its holders must claim the name before
//! the schema is created. The evidence is the cases' own: an error a body
//! raises with a chosen SQLSTATE and message, the bound's budget error, the
//! fixture's refusal and SQLSTATEs. Every observation waits in a bounded loop
//! for the state it needs.
use super::{ABANDONED, CaseSchema, PANICKED, Steps, UNTIMED, caught, steps};
use crate::{
    decision_read::profiled_on,
    fixture,
    support::{OBSERVE, Result, bounded, combine, require},
};
use sqlx::{AssertSqlSafe, PgConnection};
use std::time::Duration;
use tokio::time::Instant;

/// The error of a statement the fixture gave up on.
const EXPIRED: &str = "local operation exceeded two-second budget";

/// A body's own failure: a chosen SQLSTATE and message, whatever the server's
/// language.
const RAISE: &str = "DO $$ BEGIN RAISE EXCEPTION 'a case body failed on purpose' \
                     USING ERRCODE = 'P0001'; END $$";
const RAISED: (&str, &str) = ("P0001", "a case body failed on purpose");

/// Objects of the kinds the decision cases create, with some that PostgreSQL
/// creates alongside them: an identity sequence, an array type and an index.
fn objects(schema: &CaseSchema) -> String {
    let (mood, items) = (schema.object("mood"), schema.object("items"));
    let (listed, counter) = (schema.object("listed"), schema.object("counter"));
    let answer = schema.object("answer");
    format!(
        "CREATE TYPE {mood} AS ENUM ('calm'); \
         CREATE TABLE {items} (id integer GENERATED ALWAYS AS IDENTITY, mood {mood}); \
         CREATE INDEX ON {items} (mood); \
         CREATE VIEW {listed} AS SELECT id FROM {items}; \
         CREATE SEQUENCE {counter}; \
         CREATE FUNCTION {answer}() RETURNS integer LANGUAGE sql AS 'SELECT 1'"
    )
}

/// Whether `outcome` failed with exactly the database error `(code, message)`.
fn database(outcome: &Result, (code, message): (&str, &str)) -> bool {
    outcome
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<sqlx::Error>())
        .and_then(sqlx::Error::as_database_error)
        .is_some_and(|error| error.code().as_deref() == Some(code) && error.message() == message)
}

/// Whether `outcome` failed with a database error of SQLSTATE `code`.
fn sqlstate(outcome: &Result, code: &str) -> bool {
    outcome
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<sqlx::Error>())
        .and_then(sqlx::Error::as_database_error)
        .is_some_and(|error| error.code().as_deref() == Some(code))
}

/// Whether `outcome` failed with exactly the test-owned error `message`.
fn local(outcome: &Result, message: &str) -> bool {
    outcome
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<std::io::Error>())
        .is_some_and(|error| error.to_string() == message)
}

/// Nothing when `expected` holds; otherwise what happened, kept whole, with
/// the failed expectation.
fn unless(expected: Result, happened: Result) -> Result {
    match expected {
        Ok(()) => Ok(()),
        Err(failure) => combine(happened, Err(failure)),
    }
}

/// Whether the steps failed in the body alone, as `body` describes.
fn body_alone(steps: &Steps, body: impl FnOnce(&Result) -> bool) -> bool {
    body(&steps.body) && steps.closed.is_ok() && steps.removed.is_ok()
}

/// Wait until `check`, one boolean about `value`, holds.
async fn observed(session: &mut PgConnection, check: &'static str, value: &str) -> Result {
    let deadline = Instant::now() + OBSERVE;
    loop {
        let holds: bool = bounded(
            sqlx::query_scalar(check)
                .bind(value)
                .fetch_one(&mut *session),
        )
        .await??;
        if holds {
            return Ok(());
        }
        require!(
            Instant::now() < deadline,
            "the expected state did not appear"
        )?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait until none of `names` names a schema.
async fn vanished(session: &mut PgConnection, names: &[String]) -> Result {
    for name in names {
        observed(session, "SELECT to_regnamespace($1) IS NULL", name).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_tear_down_after_a_failing_body() -> Result {
    let mut fixture = fixture().await?;
    let mut names = Vec::new();
    let failed = steps(&mut fixture, profiled_on, async |schema, _, _| {
        names.push(schema.name().to_owned());
        let created = objects(schema);
        schema.run(created).await?;
        schema.run(RAISE.to_owned()).await
    })
    .await;
    let panicked = steps(&mut fixture, profiled_on, async |schema, _, _| {
        names.push(schema.name().to_owned());
        let created = objects(schema);
        schema.run(created).await?;
        panic!("a case body panics on purpose");
    })
    .await;
    let expected = body_alone(&failed, |body| database(body, RAISED))
        && body_alone(&panicked, |body| local(body, PANICKED));
    let happened = combine(failed.combined(), panicked.combined());
    let checked = unless(
        require!(expected, "each failing body is the case's only failure"),
        happened,
    );
    let gone = vanished(&mut fixture.observer, &names).await;
    fixture.finish(combine(checked, gone)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_tear_down_after_a_statement_given_up() -> Result {
    let mut fixture = fixture().await?;
    let mut name = String::new();
    let ran = steps(&mut fixture, profiled_on, async |schema, fixture, _| {
        name = schema.name().to_owned();
        let late = schema.object("late");
        let slow = format!("CREATE TABLE {late} (marker text); SELECT pg_sleep(2.5)");
        let gave_up = schema.run(slow).await;
        // The server finishes the statement after the give-up, so teardown has
        // its table to remove; nothing reads what the server reported.
        let exists = "SELECT to_regclass($1) IS NOT NULL";
        observed(&mut fixture.observer, exists, &late).await?;
        let refused = schema.run("SELECT 1".to_owned()).await;
        if local(&refused, ABANDONED) {
            gave_up
        } else {
            combine(gave_up, refused)
        }
    })
    .await;
    let expected = body_alone(&ran, |body| local(body, EXPIRED));
    let checked = unless(
        require!(
            expected,
            "a statement given up on fails the case with the budget error alone"
        ),
        ran.combined(),
    );
    let gone = vanished(&mut fixture.observer, &[name]).await;
    fixture.finish(combine(checked, gone)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_tear_down_after_a_create_schema_given_up() -> Result {
    let mut fixture = fixture().await?;
    let mut committed = CaseSchema::new(&fixture);
    let mut never = CaseSchema::new(&fixture);
    let names = [committed.name(), never.name()].map(str::to_owned);
    // Sessions holding each schema's name in an open transaction, so CREATE
    // SCHEMA waits past the bound. The second is ended only after teardown.
    let mut holders = Vec::new();
    let body = caught(async {
        fixture.policy(UNTIMED).await?;
        for name in &names {
            let mut holder = bounded(fixture.pool.acquire()).await??.detach();
            bounded(sqlx::raw_sql(UNTIMED).execute(&mut holder)).await??;
            let claim = format!("BEGIN; CREATE SCHEMA {name}");
            bounded(sqlx::raw_sql(AssertSqlSafe(claim)).execute(&mut holder)).await??;
            holders.push(holder);
        }
        let first = committed.create().await;
        let second = never.create().await;
        // The first name is released, so its abandoned CREATE SCHEMA commits;
        // teardown ends the second while it still waits.
        let mut released = holders.remove(0);
        bounded(sqlx::raw_sql("ROLLBACK").execute(&mut released)).await??;
        drop(released);
        let exists = "SELECT to_regnamespace($1) IS NOT NULL";
        observed(&mut fixture.observer, exists, &names[0]).await?;
        let expected = local(&first, EXPIRED) && local(&second, EXPIRED);
        unless(
            require!(
                expected,
                "the fixture gave up on both CREATE SCHEMA statements"
            ),
            combine(first, second),
        )
    })
    .await;
    let removed = combine(committed.remove().await, never.remove().await);
    drop(holders);
    let gone = vanished(&mut fixture.observer, &names).await;
    fixture.finish(combine(combine(body, removed), gone)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_keep_a_teardown_failure_with_the_body_result() -> Result {
    let mut fixture = fixture().await?;
    let mut name = String::new();
    let ran = steps(&mut fixture, profiled_on, async |schema, _, _| {
        name = schema.name().to_owned();
        // The body drops its schema itself, so teardown finds none to drop: it
        // adds IF EXISTS only for a schema whose creation is unknown.
        let dropped = format!("DROP SCHEMA {} CASCADE", schema.name());
        schema.run(dropped).await?;
        schema.run(RAISE.to_owned()).await
    })
    .await;
    let expected =
        database(&ran.body, RAISED) && ran.closed.is_ok() && sqlstate(&ran.removed, "3F000");
    let checked = unless(
        require!(
            expected,
            "the teardown failure is kept beside the body's own"
        ),
        ran.combined(),
    );
    let gone = vanished(&mut fixture.observer, &[name]).await;
    fixture.finish(combine(checked, gone)).await
}
