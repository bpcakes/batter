//! Body SQL owns the session the runner reads its transaction from. A body
//! that commits on its own and then replaces prepared statements, or places
//! its own `text` type first in the search path, must neither make a reading
//! report the original transaction nor have its own code run by one.
use super::commit_submission::Sessions;
use super::*;
use batter_core::operation::OperationError;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgRerunAuthorization, PgRerunOutcome, PgScopeError,
    run_atomic, run_atomic_profiled_rerun_in,
};
use sqlx::PgPool;
use std::sync::atomic::{AtomicUsize, Ordering};
use support::require;

struct Case<'a> {
    pool: &'a PgPool,
    sessions: &'a Sessions,
    table: &'a str,
    shadow: &'a str,
}

impl Case<'_> {
    async fn count(&self, relation: &str) -> Result<i64> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {relation}"
        )))
        .fetch_one(&self.sessions.observer)
        .await?)
    }

    fn statement(&self, template: &str) -> sqlx::AssertSqlSafe<String> {
        sqlx::AssertSqlSafe(
            template
                .replace("{table}", self.table)
                .replace("{shadow}", self.shadow),
        )
    }
}

async fn with_case(
    fixture: &mut support::Fixture,
    name: &str,
    check: impl AsyncFnOnce(&Case<'_>) -> Result,
) -> Result {
    let table = format!("batter_tamper_{name}_{}", fixture.key);
    let shadow = format!("batter_tamper_shadow_{name}_{}", fixture.key);
    // A `text` domain whose check records every value it sees: any reading
    // that resolves `text` through the search path runs it.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table}(id integer); CREATE SCHEMA {shadow}; \
         CREATE TABLE {shadow}.seen(id integer); \
         CREATE FUNCTION {shadow}.record(value pg_catalog.text) RETURNS boolean \
           LANGUAGE sql AS 'INSERT INTO {shadow}.seen VALUES (1) RETURNING true'; \
         CREATE DOMAIN {shadow}.text AS pg_catalog.text CHECK ({shadow}.record(VALUE))"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let body = unwound(check(&Case {
        pool: &fixture.pool,
        sessions: &sessions,
        table: &table,
        shadow: &shadow,
    }))
    .await;
    sessions.close().await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE {table}; DROP SCHEMA {shadow} CASCADE"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    support::combine(body, cleanup)
}

fn scope_lost<T, E>(error: &PgAtomicError<T, E>) -> bool {
    matches!(
        error,
        PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost { .. })
    )
}

// Commit, then forge every prepared statement that reads the transaction ID so
// it answers with the original one, and stay outside any transaction block.
async fn commit_and_forge(case: &Case<'_>, sql: &mut batter_sqlx::PgScopedSql<'_>) -> Result {
    let original: String = sqlx::query_scalar("SELECT pg_catalog.pg_current_xact_id()::text")
        .fetch_one(sql.executor())
        .await?;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pg_catalog.pg_prepared_statements \
         WHERE statement LIKE '%pg_current_xact_id_if_assigned%' \
           AND statement NOT LIKE '%unnest%'",
    )
    .fetch_all(sql.executor())
    .await?;
    sqlx::raw_sql(case.statement("INSERT INTO {table} VALUES (1); COMMIT"))
        .execute(sql.executor())
        .await?;
    for name in names {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DEALLOCATE \"{name}\"; PREPARE \"{name}\" AS SELECT '{original}'::text, \
             'read committed'::text, 'off'::text"
        )))
        .execute(sql.executor())
        .await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn forged_prepared_statements_never_identify_a_committed_body() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "forged", async |case| {
        // The first operation's validation is the reading a cache would keep;
        // the second operation commits, forges and rejects. Recovery's ROLLBACK
        // TO then fails outside any block, and the probe reads the session.
        let error = run_atomic(case.pool, async |scope| {
            scope
                .application(async |sql| {
                    sqlx::raw_sql("SELECT 1").execute(sql.executor()).await?;
                    Ok::<_, sqlx::Error>(())
                })
                .await?;
            let failure = scope
                .application(async |sql| {
                    commit_and_forge(case, sql).await.unwrap();
                    Err::<(), _>(sqlx::Error::Protocol("rejected after COMMIT".into()))
                })
                .await
                .unwrap_err();
            assert!(matches!(failure, PgScopeError::Terminal(_)));
            Ok::<_, PgScopeError<sqlx::Error>>(1)
        })
        .await
        .unwrap_err();
        assert!(scope_lost(&error), "a forged reading is no identification");
        // Through the rerun entry point the body runs once.
        let calls = AtomicUsize::new(0);
        let outcome = run_atomic_profiled_rerun_in(
            &case.sessions.database,
            case.sessions.owner.context(),
            "tamper.forged",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                scope
                    .application(async |sql| {
                        commit_and_forge(case, sql).await.unwrap();
                        Err::<i32, _>(sqlx::Error::Protocol("rejected after COMMIT".into()))
                    })
                    .await
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "never run twice");
        let PgRerunOutcome::Single(Err(OperationError::Failed(error))) = outcome else {
            panic!("a single, final attempt");
        };
        assert!(scope_lost(&error));
        require!(
            case.count(case.table).await? == 2,
            "each body's own COMMIT published its write once"
        )
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn shadowed_catalog_names_never_run_body_code_in_a_reading() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "shadowed", async |case| {
        // After its own COMMIT the session is outside any block: a reading
        // that ran the domain's check would commit the recorded row itself.
        let shadowed = "INSERT INTO {table} VALUES (1); COMMIT; \
             SET search_path = {shadow}, pg_catalog";
        // The plain runner: recovery fails, and the probe reads continuity.
        let error = run_atomic(case.pool, async |scope| {
            let failure = scope
                .application(async |sql| {
                    sqlx::raw_sql(case.statement(shadowed))
                        .execute(sql.executor())
                        .await?;
                    Err::<(), _>(sqlx::Error::Protocol("rejected after COMMIT".into()))
                })
                .await
                .unwrap_err();
            assert!(matches!(failure, PgScopeError::Terminal(_)));
            Ok::<_, PgScopeError<sqlx::Error>>(1)
        })
        .await
        .unwrap_err();
        assert!(scope_lost(&error));
        // The profiled runner: the body returns Ok, and the profiled
        // observation validates the session.
        let outcome = run_atomic_profiled_rerun_in(
            &case.sessions.database,
            case.sessions.owner.context(),
            "tamper.shadowed",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                scope
                    .application(async |sql| {
                        sqlx::raw_sql(case.statement(shadowed))
                            .execute(sql.executor())
                            .await?;
                        Ok::<i32, sqlx::Error>(2)
                    })
                    .await
            },
        )
        .await;
        let PgRerunOutcome::Single(Err(OperationError::Failed(error))) = outcome else {
            panic!("a single, final attempt");
        };
        assert!(scope_lost(&error));
        let seen = case.count(&format!("{}.seen", case.shadow)).await?;
        let committed = case.count(case.table).await?;
        support::combine(
            require!(seen == 0, "no reading ran the body's domain check"),
            require!(committed == 2, "each body's own COMMIT published its write"),
        )
    })
    .await;
    fixture.finish(body).await
}
