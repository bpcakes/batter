//! The case schema fixture (the parent module) tested on its own:
//! - teardown follows a body that fails or panics;
//! - an abandoned CREATE SCHEMA, or an abandoned statement in a created schema,
//!   leaves nothing behind, whether the fixture gave up on it or its call was
//!   dropped;
//! - a teardown failure is kept with the body's result.
//!
//! The runner covers the paths a case can reach. The schema's own steps are
//! used directly only where a scenario must act between them.
use super::{ABANDONED, CaseSchema, PANICKED, UNTIMED, caught, decision_case};
use crate::{
    fixture,
    support::{Fixture, OBSERVE, Result, bounded, combine, require, retained},
};
use batter_core::BoxError;
use sqlx::{AssertSqlSafe, PgConnection};
use std::time::Duration;
use tokio::time::Instant;

/// The error of a statement the fixture gave up on.
const EXPIRED: &str = "local operation exceeded two-second budget";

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

/// What an error keeps, or nothing for a success.
fn causes(outcome: &Result) -> Vec<String> {
    outcome.as_ref().err().map(retained).unwrap_or_default()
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

/// Whether none of `names` names a schema.
async fn gone(session: &mut PgConnection, names: &[String]) -> Result<bool> {
    let none = "SELECT bool_and(to_regnamespace(name) IS NULL) FROM unnest($1::text[]) AS name";
    let none: Option<bool> =
        bounded(sqlx::query_scalar(none).bind(names).fetch_one(session)).await??;
    Ok(none == Some(true))
}

/// Finish a fresh fixture with `checked`: the schemas `names` are gone, and
/// the cases' results kept exactly what they should.
async fn concluded(names: &[String], checked: Result) -> Result {
    let mut fixture = fixture().await?;
    let gone = async {
        require!(
            gone(&mut fixture.observer, names).await?,
            "teardown left no schema and nothing created in one"
        )
    }
    .await;
    fixture.finish(combine(checked, gone)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_drop_the_schema_after_a_failed_or_panicking_body() -> Result {
    let (mut failing, mut panicking) = (String::new(), String::new());
    let failed = decision_case(async |schema, _, _| {
        failing = schema.name().to_owned();
        let created = objects(schema);
        schema.run(created).await?;
        schema.run("SELECT 1 / 0".to_owned()).await
    })
    .await;
    let panicked = decision_case(async |schema, _, _| {
        panicking = schema.name().to_owned();
        let created = objects(schema);
        schema.run(created).await?;
        panic!("a case body panics on purpose");
    })
    .await;
    let checked = require!(
        causes(&failed) == ["22012", "division by zero"],
        "the failed body's error is kept, and nothing else failed"
    )
    .and_then(|()| {
        require!(
            causes(&panicked) == [PANICKED],
            "the panicking body's failure is kept, and nothing else failed"
        )
    });
    concluded(&[failing, panicking], checked).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_leave_nothing_from_an_abandoned_create_schema() -> Result {
    let mut fixture = fixture().await?;
    let mut committed = CaseSchema::new(&fixture);
    let mut cut = CaseSchema::new(&fixture);
    let mut never = CaseSchema::new(&fixture);
    let names = [committed.name(), cut.name(), never.name()].map(str::to_owned);
    // Sessions holding each schema's name in an open transaction, so CREATE
    // SCHEMA waits. The last is ended only after teardown.
    let mut holders = Vec::new();
    let body = caught(async {
        for name in &names {
            let mut holder = bounded(fixture.pool.acquire()).await??.detach();
            bounded(sqlx::raw_sql(UNTIMED).execute(&mut holder)).await??;
            let claim = format!("BEGIN; CREATE SCHEMA {name}");
            bounded(sqlx::raw_sql(AssertSqlSafe(claim)).execute(&mut holder)).await??;
            holders.push(holder);
        }
        for schema in [&mut committed, &mut never] {
            let gave_up = schema.create().await;
            require!(
                causes(&gave_up) == [EXPIRED],
                "the fixture gave up on CREATE SCHEMA"
            )?;
        }
        // A create call dropped while its CREATE SCHEMA waits.
        let waiting = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity \
                       WHERE wait_event_type = 'Lock' AND query = $1)";
        let statement = format!("CREATE SCHEMA {}", cut.name());
        tokio::select! {
            created = cut.create() => created.and(Err(BoxError::from(
                "the create call returned while its CREATE SCHEMA should still wait",
            )))?,
            seen = observed(&mut fixture.observer, waiting, &statement) => seen?,
        }
        // Two names are released, so their abandoned CREATE SCHEMA statements
        // commit; the third never does, and teardown ends it while it waits.
        for mut released in holders.drain(..2) {
            bounded(sqlx::raw_sql("ROLLBACK").execute(&mut released)).await??;
        }
        let exists = "SELECT to_regnamespace($1) IS NOT NULL";
        for name in &names[..2] {
            observed(&mut fixture.observer, exists, name).await?;
        }
        Ok(())
    })
    .await;
    let removed = combine(
        combine(committed.remove().await, cut.remove().await),
        never.remove().await,
    );
    drop(holders);
    let checked = async {
        require!(
            gone(&mut fixture.observer, &names).await?,
            "teardown left no schema behind"
        )
    }
    .await;
    fixture
        .finish(combine(combine(body, removed), checked))
        .await
}

/// After the fixture abandoned `schema`'s connection: a further statement is
/// refused unsent, the abandoned statement still commits `late`, and its
/// backend's last statement stays the abandoned one.
async fn abandoned_afterwards(
    schema: &mut CaseSchema,
    fixture: &mut Fixture,
    late: &str,
) -> Result {
    let refused = schema.run("SELECT 1".to_owned()).await;
    require!(
        causes(&refused) == [ABANDONED],
        "an abandoned connection is refused"
    )?;
    let exists = "SELECT to_regclass($1) IS NOT NULL";
    observed(&mut fixture.observer, exists, late).await?;
    let last = "SELECT count(*) FROM pg_catalog.pg_stat_activity \
                WHERE state = 'idle' AND strpos(query, $1) > 0 AND pid <> pg_backend_pid()";
    let idle: i64 = bounded(
        sqlx::query_scalar(last)
            .bind(late)
            .fetch_one(&mut fixture.observer),
    )
    .await??;
    require!(
        idle == 1,
        "the abandoned connection ran nothing after the abandoned statement"
    )
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_leave_nothing_from_an_abandoned_statement() -> Result {
    let (mut given_up, mut cut, mut severed) = (String::new(), String::new(), String::new());
    let running = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity \
                   WHERE state = 'active' AND query = $1)";
    // A statement still running when the fixture gives up on it.
    let gave_up = decision_case(async |schema, fixture, _| {
        given_up = schema.name().to_owned();
        let late = schema.object("late");
        let slow = format!("CREATE TABLE {late} (marker text); SELECT pg_sleep(2.5)");
        let expired = schema.run(slow).await;
        require!(
            causes(&expired) == [EXPIRED],
            "the fixture gave up on the statement"
        )?;
        abandoned_afterwards(schema, fixture, &late).await
    })
    .await;
    // A statement whose call is dropped while the server runs it.
    let dropped = decision_case(async |schema, fixture, _| {
        cut = schema.name().to_owned();
        let late = schema.object("late");
        let slow = format!("CREATE TABLE {late} (marker text); SELECT pg_sleep(1)");
        tokio::select! {
            ran = schema.run(slow.clone()) => ran.and(Err(BoxError::from(
                "the statement was answered before its call was dropped",
            )))?,
            seen = observed(&mut fixture.observer, running, &slow) => seen?,
        }
        abandoned_afterwards(schema, fixture, &late).await
    })
    .await;
    // A statement whose session the server ends while it runs: an answer, but
    // not a refusal that leaves the session usable.
    let ended = decision_case(async |schema, fixture, _| {
        severed = schema.name().to_owned();
        let slow = format!(
            "CREATE TABLE {} (marker text); SELECT pg_sleep(5)",
            schema.object("late")
        );
        let terminate = "SELECT pg_terminate_backend(pid) FROM pg_catalog.pg_stat_activity \
                         WHERE state = 'active' AND query = $1";
        let (ran, terminated) = tokio::join!(schema.run(slow.clone()), async {
            observed(&mut fixture.observer, running, &slow).await?;
            let terminate = sqlx::query(terminate).bind(&slow);
            bounded(terminate.execute(&mut fixture.observer)).await??;
            Ok::<(), BoxError>(())
        });
        terminated?;
        require!(
            causes(&ran).first().map(String::as_str) == Some("57P01"),
            "the server ended the session while the statement ran"
        )?;
        let refused = schema.run("SELECT 1".to_owned()).await;
        require!(
            causes(&refused) == [ABANDONED],
            "a connection whose session ended is abandoned"
        )
    })
    .await;
    let answered = combine(combine(gave_up, dropped), ended);
    concluded(&[given_up, cut, severed], answered).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_keep_a_teardown_failure_with_the_body_result() -> Result {
    let mut name = String::new();
    let outcome = decision_case(async |schema, _, _| {
        name = schema.name().to_owned();
        // The body drops its schema itself, so teardown finds none to drop: it
        // adds IF EXISTS only for a schema whose creation is unknown.
        let dropped = format!("DROP SCHEMA {} CASCADE", schema.name());
        schema.run(dropped).await?;
        schema.run("SELECT 1 / 0".to_owned()).await
    })
    .await;
    let checked = require!(
        matches!(causes(&outcome).as_slice(), [body, _, teardown, _]
            if body == "22012" && teardown == "3F000"),
        "the teardown failure is kept after the body's error"
    );
    concluded(&[name], checked).await
}
