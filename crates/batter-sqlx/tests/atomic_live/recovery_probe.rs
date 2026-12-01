//! The continuity probe after a native failure that follows body SQL. A body
//! that ended its own transaction stays uncertain; never-submitted needs a
//! probe that reached the original transaction, or no session at all.
use super::commit_submission::{Sessions, end_session};
use super::policy::{Failure, Policy};
use super::*;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgTransactionError, run_atomic, run_atomic_fail_fast_with,
};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::sync::Arc;
use support::require;

struct Case<'a> {
    pool: &'a PgPool,
    sessions: &'a Sessions,
    table: &'a str,
}

impl Case<'_> {
    async fn rows(&self) -> Result<i64> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {}",
            self.table
        )))
        .fetch_one(&self.sessions.observer)
        .await?)
    }

    fn statement(&self, template: &str) -> sqlx::AssertSqlSafe<String> {
        sqlx::AssertSqlSafe(template.replace("{table}", self.table))
    }
}

async fn with_case(
    fixture: &mut support::Fixture,
    name: &str,
    check: impl AsyncFnOnce(&Case<'_>) -> Result,
) -> Result {
    let table = format!("batter_probe_{name}_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table}(id integer)"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let body = unwound(check(&Case {
        pool: &fixture.pool,
        sessions: &sessions,
        table: &table,
    }))
    .await;
    sessions.close().await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&mut fixture.observer)
        .await
        .map(|_| ())
        .map_err(Into::into);
    support::combine(body, cleanup)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn body_commit_then_error_is_uncertain_and_keeps_the_native_cause() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "commit", async |case| {
        let mut received = None;
        let error = run_atomic(case.pool, async |scope| {
            let failure = scope
                .application(async |sql| {
                    sqlx::raw_sql(case.statement("INSERT INTO {table} VALUES (1); COMMIT"))
                        .execute(sql.executor())
                        .await?;
                    Err::<(), _>(sqlx::Error::Protocol("private rejection".into()))
                })
                .await
                .unwrap_err();
            let PgScopeError::Terminal(PgScopeFailure::Recovery {
                application,
                recovery,
            }) = failure
            else {
                panic!("savepoint recovery fails after the body's own COMMIT");
            };
            assert!(matches!(application, sqlx::Error::Protocol(_)));
            received = Some(recovery);
            Ok::<_, std::io::Error>(3)
        })
        .await
        .unwrap_err();
        // The probe read no transaction at all: the body ended it.
        let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Ok(3),
            cause: PgScopeLoss::Transaction(cause),
        }) = error
        else {
            panic!("a body COMMIT observed by the probe is never never-submitted");
        };
        let received = received.expect("the body received the loss");
        assert!(Arc::ptr_eq(&cause, &received), "the first cause is shared");
        assert!(
            matches!(*cause, PgTransactionError::Query(_)),
            "the native recovery failure is retained, not replaced by the probe"
        );
        assert_eq!(
            case.rows().await?,
            1,
            "the body's COMMIT published its write"
        );
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn swallowed_failure_after_body_commit_is_uncertain_and_alone_never_submitted() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "swallowed", async |case| {
        // The body commits, opens a replacement, fails in it and hides the
        // error: validation fails natively in an aborted replacement block.
        let escape = "INSERT INTO {table} VALUES (1); COMMIT; BEGIN; SELECT 1/0";
        let error = run_atomic(case.pool, async |scope| {
            let failure = scope
                .application(async |sql| {
                    let _ = sqlx::raw_sql(case.statement(escape))
                        .execute(sql.executor())
                        .await;
                    Ok::<_, sqlx::Error>(())
                })
                .await
                .unwrap_err();
            assert!(matches!(
                failure,
                PgScopeError::Terminal(PgScopeFailure::Transaction(_))
            ));
            Ok::<_, std::io::Error>(4)
        })
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost { result: Ok(4), .. })
        ));
        let error = run_atomic_fail_fast_with(case.pool, &Policy, async |mut scope| {
            let failure = scope
                .sql(async |sql| {
                    let _ = sqlx::raw_sql(case.statement(escape))
                        .execute(sql.executor())
                        .await;
                    Ok(())
                })
                .await
                .unwrap_err();
            assert!(matches!(failure, Failure::Scope(_)));
            Ok(5)
        })
        .await
        .unwrap_err();
        let Failure::Completion(outcome) = error else {
            panic!("the fail-fast probe also observes the body's COMMIT");
        };
        assert!(matches!(
            *outcome,
            PgAtomicUncertainty::ScopeLost { result: Ok(5), .. }
        ));
        assert_eq!(case.rows().await?, 2, "both bodies published their writes");
        // Without transaction control the guard still identifies the original
        // transaction: an aborted original never committed.
        let error = run_atomic_fail_fast_with(case.pool, &Policy, async |mut scope| {
            let failure = scope
                .sql(async |sql| {
                    let _ =
                        sqlx::raw_sql(case.statement("INSERT INTO {table} VALUES (1); SELECT 1/0"))
                            .execute(sql.executor())
                            .await;
                    Ok(())
                })
                .await
                .unwrap_err();
            assert!(matches!(failure, Failure::Scope(_)));
            Ok(6)
        })
        .await
        .unwrap_err();
        let Failure::NotSubmitted(evidence) = error else {
            panic!("the probe reached the original transaction");
        };
        let (Ok(6), PgScopeLoss::Transaction(cause)) = evidence.into_parts() else {
            panic!("output and native cause retained");
        };
        assert!(matches!(*cause, PgTransactionError::Query(_)));
        assert_eq!(
            case.rows().await?,
            2,
            "the aborted original committed nothing"
        );
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

// A one-session pool an observer can find before the body runs any
// statement, when the backend's last statement is the runner's SAVEPOINT.
pub(super) fn named_pool(pool: &PgPool, name: &str) -> PgPool {
    let options = (*pool.connect_options()).clone().application_name(name);
    PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .connect_lazy_with(options)
}

// Read the runner's own savepoint name: deliberate manipulation, test only.
pub(super) async fn runner_savepoint(observer: &PgPool, name: &str) -> Result<String> {
    let statement: String = sqlx::query_scalar(
        "SELECT query FROM pg_stat_activity \
         WHERE application_name = $1 AND state = 'idle in transaction'",
    )
    .bind(name)
    .fetch_one(observer)
    .await?;
    let savepoint = statement.strip_prefix("SAVEPOINT ").unwrap_or_default();
    let generated = savepoint
        .strip_prefix("batter_")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    require!(generated, "last statement was not a runner savepoint")?;
    Ok(savepoint.to_owned())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn released_runner_savepoint_with_open_transaction_stays_uncertain() -> Result {
    let mut fixture = fixture().await?;
    let name = format!("batter_probe_{}", fixture.key);
    let body = with_case(&mut fixture, "released", async |case| {
        let named = named_pool(case.pool, &name);
        let checked = unwound(released_savepoints(case, &named, &name)).await;
        named.close().await;
        let committed = case
            .rows()
            .await
            .and_then(|rows| require!(rows == 0, "an aborted original committed nothing"));
        support::combine(checked, committed)
    })
    .await;
    fixture.finish(body).await
}

// Both runners, with the body releasing the runner's own savepoint by name.
async fn released_savepoints(case: &Case<'_>, named: &PgPool, name: &str) -> Result {
    let observer = &case.sessions.observer;
    let release = "RELEASE SAVEPOINT {savepoint}; INSERT INTO {table} VALUES (1)";
    // The ordinary runner: the body releases its operation savepoint.
    let error = run_atomic(named, async |scope| {
        scope
            .application(async |sql| {
                let savepoint = runner_savepoint(observer, name).await.unwrap();
                let statement = case.statement(&release.replace("{savepoint}", &savepoint));
                sqlx::raw_sql(statement).execute(sql.executor()).await?;
                Err::<(), _>(sqlx::Error::Protocol("open transaction".into()))
            })
            .await?;
        Ok::<_, PgScopeError<sqlx::Error>>(7)
    })
    .await
    .unwrap_err();
    // The failed ROLLBACK TO aborted the original block, and no runner
    // savepoint is left to tell it from a replacement after a body COMMIT.
    let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
        result: Err(PgScopeError::Terminal(PgScopeFailure::Recovery { recovery, .. })),
        cause: PgScopeLoss::Transaction(cause),
    }) = error
    else {
        panic!("an unidentifiable transaction block stays uncertain");
    };
    assert!(Arc::ptr_eq(&cause, &recovery));
    // The fail-fast runner: the body releases the guard made at birth.
    let error = run_atomic_fail_fast_with(named, &Policy, async |mut scope| {
        scope
            .sql(async |sql| {
                let savepoint = runner_savepoint(observer, name).await.unwrap();
                let statement = case.statement(&release.replace("{savepoint}", &savepoint));
                sqlx::raw_sql(statement).execute(sql.executor()).await?;
                Err::<(), _>(Failure::Rejected("open transaction"))
            })
            .await?;
        Ok(8)
    })
    .await
    .unwrap_err();
    let Failure::Completion(outcome) = error else {
        panic!("an unidentifiable transaction block stays uncertain");
    };
    let PgAtomicUncertainty::ScopeLost {
        result: Err(Failure::Scope(failure)),
        cause: PgScopeLoss::Transaction(cause),
    } = *outcome
    else {
        panic!("body result and loss cause retained");
    };
    let PgScopeFailure::Recovery {
        application: Failure::Rejected("open transaction"),
        recovery,
    } = *failure
    else {
        panic!("rejection and native recovery cause retained");
    };
    assert!(Arc::ptr_eq(&cause, &recovery));
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn session_ended_before_recovery_never_submits() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "ended", async |case| {
        let mut received = None;
        let error = run_atomic(case.pool, async |scope| {
            let failure = scope
                .application(async |sql| {
                    sqlx::raw_sql(case.statement("INSERT INTO {table} VALUES (1)"))
                        .execute(sql.executor())
                        .await?;
                    let backend = pid(sql).await?;
                    end_session(&case.sessions.observer, backend).await.unwrap();
                    Err::<(), _>(sqlx::Error::Protocol("rejected".into()))
                })
                .await
                .unwrap_err();
            let PgScopeError::Terminal(PgScopeFailure::Recovery { recovery, .. }) = failure else {
                panic!("recovery fails on the ended session");
            };
            received = Some(recovery);
            Ok::<_, std::io::Error>(9)
        })
        .await
        .unwrap_err();
        // Nothing answered the probe: the server ended the open transaction
        // with its session, and the runner never submitted COMMIT.
        let PgAtomicError::CommitNotSubmitted(evidence) = error else {
            panic!("a session that no longer answers was never submitted");
        };
        let (Ok(9), PgScopeLoss::Transaction(cause)) = evidence.into_parts() else {
            panic!("output and recovery cause retained");
        };
        assert!(Arc::ptr_eq(&cause, received.as_ref().unwrap()));
        assert_eq!(case.rows().await?, 0);
        Ok(())
    })
    .await;
    fixture.finish(body).await
}
