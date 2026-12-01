//! Body SQL owns the session the runner reads its transaction from. A body
//! may change its search path: one that commits on its own and places its own
//! `text` type first must neither make a reading report the original
//! transaction nor have its own code run by one. Replacing the runner's
//! prepared statements forges runner-owned session state and is outside the
//! runner's guarantees; the forging case pins how the readings are written
//! instead. Every continuity reading is parsed afresh, so that case fails if
//! one is ever cached again; the profiled runners' prepared profile check,
//! which the case forges too, never runs after body SQL.
use super::commit_submission::Sessions;
use super::policy::{Failure, Policy};
use super::*;
use batter_core::operation::OperationError;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgRerunAuthorization, PgRerunOutcome, PgScopeError,
    PgScopeLoss, PgTransactionError, run_atomic, run_atomic_fail_fast_with, run_atomic_profiled,
    run_atomic_profiled_fail_fast_with, run_atomic_profiled_rerun_in,
};
use sqlx::{PgPool, Row};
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

// Commit, then forge every prepared statement that reads the transaction ID,
// whatever else it reads: each is prepared again under its own name and
// parameter types with only the XID expression replaced by the original
// transaction's, so it answers as before except that it claims the original
// transaction. The session stays outside any transaction block. These
// statements run unprepared, so none of them is forged.
async fn commit_and_forge(case: &Case<'_>, sql: &mut batter_sqlx::PgScopedSql<'_>) -> Result {
    let original: String = sqlx::raw_sql("SELECT pg_catalog.pg_current_xact_id()::text")
        .fetch_one(sql.executor())
        .await?
        .try_get(0)?;
    let cached = sqlx::raw_sql(
        "SELECT name, statement, parameter_types::pg_catalog.text[] \
         FROM pg_catalog.pg_prepared_statements \
         WHERE statement LIKE '%pg_current_xact_id_if_assigned()%'",
    )
    .fetch_all(sql.executor())
    .await?;
    sqlx::raw_sql(case.statement("INSERT INTO {table} VALUES (1); COMMIT"))
        .execute(sql.executor())
        .await?;
    let claimed = format!("'{original}'::pg_catalog.xid8");
    for row in cached {
        let name: String = row.try_get(0)?;
        let statement: String = row.try_get(1)?;
        let parameters: Vec<String> = row.try_get(2)?;
        let statement = statement
            .replace("pg_catalog.pg_current_xact_id_if_assigned()", &claimed)
            .replace("pg_current_xact_id_if_assigned()", &claimed);
        let parameters = match parameters.as_slice() {
            [] => String::new(),
            types => format!("({})", types.join(", ")),
        };
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DEALLOCATE \"{name}\"; PREPARE \"{name}\"{parameters} AS {statement}"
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
        forged_operations_that_return(case).await;
        forged_fail_fast_calls(case).await;
        require!(
            case.count(case.table).await? == 6,
            "only each body's own COMMIT published its write, once"
        )
    })
    .await;
    fixture.finish(body).await
}

// A recoverable operation returns Ok after committing and forging: the reading
// after it, before the runner's RELEASE touches the savepoint, finds the
// transaction gone, with or without a profile.
async fn forged_operations_that_return(case: &Case<'_>) {
    for profiled in [false, true] {
        let work = async |scope: &mut batter_sqlx::PgAtomicScope| {
            scope
                .application(async |sql| {
                    sqlx::raw_sql("SELECT 1").execute(sql.executor()).await?;
                    Ok::<_, sqlx::Error>(())
                })
                .await?;
            scope
                .application(async |sql| {
                    commit_and_forge(case, sql).await.unwrap();
                    Ok::<_, sqlx::Error>(())
                })
                .await?;
            Ok::<_, PgScopeError<sqlx::Error>>(2)
        };
        let error = if profiled {
            run_atomic_profiled(case.pool, &case.sessions.profile, work).await
        } else {
            run_atomic(case.pool, work).await
        }
        .unwrap_err();
        let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            cause: PgScopeLoss::Transaction(cause),
            ..
        }) = error
        else {
            panic!("a forged reading is no identification (profiled: {profiled})");
        };
        assert!(
            matches!(*cause, PgTransactionError::TransactionBoundaryLost),
            "the reading, not the RELEASE, found it (profiled: {profiled})"
        );
    }
}

// A fail-fast call returns Ok after committing and forging, so only the
// reading after it can find the transaction gone: the continuity reading,
// which the earlier call's validation already ran, in both runners. The
// profiled one's prepared profile check ran before each call and is forged,
// but never runs after body SQL. Recovery never runs, so no rollback to a
// savepoint answers in their place.
async fn forged_fail_fast_calls(case: &Case<'_>) {
    for runner in [FailFast::Plain, FailFast::Profiled] {
        let work = async |mut scope: batter_sqlx::PgPolicyScope<'_, i64, Policy>| {
            scope
                .sql(async |sql| {
                    sqlx::raw_sql("SELECT 1").execute(sql.executor()).await?;
                    Ok(())
                })
                .await?;
            scope
                .sql(async |sql| {
                    commit_and_forge(case, sql).await.unwrap();
                    Ok(())
                })
                .await?;
            Ok(3)
        };
        let error = match runner {
            FailFast::Plain => run_atomic_fail_fast_with(case.pool, &Policy, work).await,
            FailFast::Profiled => {
                run_atomic_profiled_fail_fast_with(case.pool, &case.sessions.profile, &Policy, work)
                    .await
            }
        }
        .unwrap_err();
        let Failure::Completion(outcome) = error else {
            panic!("a forged reading is no identification ({runner:?})");
        };
        let PgAtomicUncertainty::ScopeLost {
            result: Err(Failure::Scope(_)),
            cause: PgScopeLoss::Transaction(cause),
        } = *outcome
        else {
            panic!("the validation reading found the transaction gone ({runner:?})");
        };
        assert!(
            matches!(*cause, PgTransactionError::TransactionBoundaryLost),
            "{runner:?}"
        );
    }
}

// Which fail-fast runner validates the forging call.
#[derive(Clone, Copy, Debug)]
enum FailFast {
    Plain,
    Profiled,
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
        // The profiled runner: the body returns Ok, and the reading after it
        // is the continuity reading alone.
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
