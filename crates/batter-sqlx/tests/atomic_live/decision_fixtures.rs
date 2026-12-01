//! The live decision cases' schema fixture (see `decision_schema`) tested on
//! its own: teardown follows a body that fails or panics, an abandoned
//! statement leaves nothing behind, and a teardown failure is kept with the
//! body's result.
use super::{
    decision_schema::{ABANDONED, CaseSchema, PANICKED, UNTIMED, caught},
    fixture,
    support::{OBSERVE, Result, bounded, combine, require, retained},
};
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

/// Wait until `check`, one boolean about `name`, holds.
async fn observed(session: &mut PgConnection, check: &'static str, name: &str) -> Result {
    let deadline = Instant::now() + OBSERVE;
    loop {
        let holds: bool = bounded(
            sqlx::query_scalar(check)
                .bind(name)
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

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_drop_the_schema_after_a_failed_or_panicking_body() -> Result {
    let mut fixture = fixture().await?;
    let mut failing = CaseSchema::new(&fixture);
    let mut panicking = CaseSchema::new(&fixture);
    let names = [failing.name().to_owned(), panicking.name().to_owned()];
    let failed = caught(async {
        failing.create().await?;
        failing.run(objects(&failing)).await?;
        failing.run("SELECT 1 / 0".to_owned()).await
    })
    .await;
    let panicked = caught(async {
        panicking.create().await?;
        panicking.run(objects(&panicking)).await?;
        panic!("a case body panics on purpose");
    })
    .await;
    let failed = combine(failed, failing.remove().await);
    let panicked = combine(panicked, panicking.remove().await);
    let checked = async {
        let failed = failed.as_ref().err().map(retained).unwrap_or_default();
        let panicked = panicked.as_ref().err().map(retained).unwrap_or_default();
        require!(
            failed == ["22012", "division by zero"],
            "the failed body's error is kept, and teardown adds none"
        )?;
        require!(
            panicked == [PANICKED],
            "the panicking body's failure is kept, and teardown adds none"
        )?;
        require!(
            gone(&mut fixture.observer, &names).await?,
            "teardown dropped both schemas and everything in them"
        )
    }
    .await;
    fixture.finish(checked).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_leave_nothing_from_an_abandoned_statement() -> Result {
    let mut fixture = fixture().await?;
    let mut committed = CaseSchema::new(&fixture);
    let mut never = CaseSchema::new(&fixture);
    let mut abandoned = CaseSchema::new(&fixture);
    let names = [committed.name(), never.name(), abandoned.name()].map(str::to_owned);
    let late = abandoned.object("late");
    // Sessions holding a schema's name in an open transaction. The one that
    // stays is ended only after teardown.
    let mut holders = Vec::new();
    let body = caught(async {
        // Each CREATE SCHEMA waits past the bound while another transaction
        // holds its name.
        for name in [committed.name(), never.name()] {
            let mut holder = bounded(fixture.pool.acquire()).await??.detach();
            bounded(sqlx::raw_sql(UNTIMED).execute(&mut holder)).await??;
            let claim = format!("BEGIN; CREATE SCHEMA {name}");
            bounded(sqlx::raw_sql(AssertSqlSafe(claim)).execute(&mut holder)).await??;
            holders.push(holder);
        }
        for schema in [&mut committed, &mut never] {
            let gave_up = schema.create().await;
            let causes = gave_up.as_ref().err().map(retained).unwrap_or_default();
            require!(causes == [EXPIRED], "the fixture gave up on CREATE SCHEMA")?;
        }
        // One name is released, so its abandoned CREATE SCHEMA commits; the
        // other's never does, and teardown ends it while it still waits.
        let mut released = holders.remove(0);
        bounded(sqlx::raw_sql("ROLLBACK").execute(&mut released)).await??;
        drop(released);
        let exists = "SELECT to_regnamespace($1) IS NOT NULL";
        observed(&mut fixture.observer, exists, committed.name()).await?;
        // A table created in the schema by a statement still running when the
        // fixture gives up, which commits afterwards.
        abandoned.create().await?;
        let slow = format!("CREATE TABLE {late} (marker text); SELECT pg_sleep(2.5)");
        let gave_up = abandoned.run(slow).await;
        let causes = gave_up.as_ref().err().map(retained).unwrap_or_default();
        require!(causes == [EXPIRED], "the fixture gave up on the statement")?;
        let refused = abandoned.run("SELECT 1".to_owned()).await;
        let causes = refused.as_ref().err().map(retained).unwrap_or_default();
        require!(
            causes == [ABANDONED],
            "a connection the fixture gave up on is refused"
        )?;
        observed(
            &mut fixture.observer,
            "SELECT to_regclass($1) IS NOT NULL",
            &late,
        )
        .await?;
        // Its backend's last statement is still the abandoned one: the refused
        // statement never reached it.
        let last = "SELECT count(*) FROM pg_catalog.pg_stat_activity \
                    WHERE state = 'idle' AND strpos(query, $1) > 0 AND pid <> pg_backend_pid()";
        let idle: i64 = bounded(
            sqlx::query_scalar(last)
                .bind(&late)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            idle == 1,
            "the abandoned connection ran nothing after the statement given up on"
        )
    })
    .await;
    let removed = combine(
        combine(committed.remove().await, never.remove().await),
        abandoned.remove().await,
    );
    drop(holders);
    let checked = async {
        require!(
            gone(&mut fixture.observer, &names).await?,
            "teardown left no schema and nothing the abandoned statements created"
        )
    }
    .await;
    fixture
        .finish(combine(combine(body, removed), checked))
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_keep_a_teardown_failure_with_the_body_result() -> Result {
    let mut fixture = fixture().await?;
    let mut schema = CaseSchema::new(&fixture);
    let name = schema.name().to_owned();
    let body = caught(async {
        schema.create().await?;
        // The body drops its schema itself, so teardown finds none to drop: it
        // adds IF EXISTS only for a schema whose creation is unknown.
        schema.run(format!("DROP SCHEMA {name} CASCADE")).await?;
        schema.run("SELECT 1 / 0".to_owned()).await
    })
    .await;
    let outcome = combine(body, schema.remove().await);
    let causes = outcome.as_ref().err().map(retained).unwrap_or_default();
    let checked = async {
        require!(
            matches!(causes.as_slice(), [body, _, teardown, _]
                if body == "22012" && teardown == "3F000"),
            "the teardown failure is kept after the body's error"
        )?;
        require!(
            gone(&mut fixture.observer, &[name]).await?,
            "nothing of the case remains"
        )
    }
    .await;
    fixture.finish(checked).await
}
