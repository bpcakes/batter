use super::commit_submission::Sessions;
use super::policy::{Failure, Policy};
use super::recovery_probe::{named_pool, runner_savepoint};
use super::*;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgTransactionError, run_atomic, run_atomic_fail_fast_with, run_atomic_profiled_fail_fast_with,
};
use sqlx::PgPool;
use std::sync::Arc;
use support::require;

struct Case<'a> {
    pool: &'a PgPool,
    named: &'a PgPool,
    application: &'a str,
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

    fn statement(&self, template: &str, savepoint: &str) -> sqlx::AssertSqlSafe<String> {
        sqlx::AssertSqlSafe(
            template
                .replace("{table}", self.table)
                .replace("{savepoint}", savepoint),
        )
    }

    async fn savepoint(&self) -> String {
        runner_savepoint(&self.sessions.observer, self.application)
            .await
            .unwrap()
    }
}

async fn with_case(
    fixture: &mut support::Fixture,
    name: &str,
    check: impl AsyncFnOnce(&Case<'_>) -> Result,
) -> Result {
    let table = format!("batter_identity_{name}_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table}(id integer)"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let named = named_pool(&fixture.pool, &table);
    let body = unwound(check(&Case {
        pool: &fixture.pool,
        named: &named,
        application: &table,
        sessions: &sessions,
        table: &table,
    }))
    .await;
    named.close().await;
    sessions.close().await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&mut fixture.observer)
        .await
        .map(|_| ())
        .map_err(Into::into);
    support::combine(body, cleanup)
}

const ROLL_PAST: &str = "ROLLBACK TO SAVEPOINT kept; INSERT INTO {table} VALUES (1)";

#[derive(Clone, Copy, Debug)]
enum RolledPast {
    Plain,
    Profiled,
    ProfiledDrift,
}

impl RolledPast {
    fn body(self) -> &'static str {
        match self {
            Self::Plain | Self::Profiled => ROLL_PAST,
            Self::ProfiledDrift => {
                "ROLLBACK TO SAVEPOINT kept; SET LOCAL row_security = off; \
                 INSERT INTO {table} VALUES (1)"
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rolled_past_operation_savepoint_stays_uncertain() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "rolled_past", async |case| {
        for runner in [
            RolledPast::Plain,
            RolledPast::Profiled,
            RolledPast::ProfiledDrift,
        ] {
            let work = async |mut scope: batter_sqlx::PgPolicyScope<'_, i64, Policy>| {
                scope
                    .sql(async |sql| {
                        sqlx::raw_sql("SAVEPOINT kept")
                            .execute(sql.executor())
                            .await?;
                        Ok(())
                    })
                    .await?;
                scope
                    .recoverable_sql(async |sql| {
                        sqlx::raw_sql(case.statement(runner.body(), ""))
                            .execute(sql.executor())
                            .await?;
                        Ok(())
                    })
                    .await?;
                Ok(8)
            };
            let error = match runner {
                RolledPast::Plain => run_atomic_fail_fast_with(case.pool, &Policy, work).await,
                RolledPast::Profiled | RolledPast::ProfiledDrift => {
                    run_atomic_profiled_fail_fast_with(
                        case.pool,
                        &case.sessions.profile,
                        &Policy,
                        work,
                    )
                    .await
                }
            }
            .unwrap_err();
            let Failure::Completion(outcome) = error else {
                panic!("a removed operation savepoint stays uncertain after Ok ({runner:?})");
            };
            let PgAtomicUncertainty::ScopeLost {
                result: Err(Failure::Scope(failure)),
                cause: PgScopeLoss::Transaction(cause),
            } = *outcome
            else {
                panic!("the propagated scope failure and its cause are retained ({runner:?})");
            };
            let PgScopeFailure::Transaction(received) = *failure else {
                panic!("the operation's loss ends the scope ({runner:?})");
            };
            assert!(Arc::ptr_eq(&cause, &received), "{runner:?}");
            assert!(matches!(*cause, PgTransactionError::Query(_)), "{runner:?}");
        }
        require!(case.rows().await? == 0, "no original transaction committed")
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn named_savepoint_release_is_noticed_only_by_the_runners_own_statement() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "named_release", async |case| {
        let mut received = None;
        let release = "RELEASE SAVEPOINT {savepoint}; INSERT INTO {table} VALUES (1)";
        let error = run_atomic(case.named, async |scope| {
            let failure = scope
                .application(async |sql| {
                    let savepoint = case.savepoint().await;
                    sqlx::raw_sql(case.statement(release, &savepoint))
                        .execute(sql.executor())
                        .await?;
                    Ok::<_, sqlx::Error>(())
                })
                .await
                .unwrap_err();
            let PgScopeError::Terminal(PgScopeFailure::Transaction(cause)) = failure else {
                panic!("the failed RELEASE ends the scope");
            };
            received = Some(cause);
            Ok::<_, std::io::Error>(7)
        })
        .await
        .unwrap_err();
        let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Ok(7),
            cause: PgScopeLoss::Transaction(cause),
        }) = error
        else {
            panic!("the runner's RELEASE noticed the removed savepoint");
        };
        assert!(Arc::ptr_eq(&cause, received.as_ref().unwrap()));
        assert!(matches!(*cause, PgTransactionError::Query(_)));
        require!(
            case.rows().await? == 0,
            "the original transaction never committed"
        )
    })
    .await;
    fixture.finish(body).await
}

const RECREATE: &str = "INSERT INTO {table} VALUES (1); COMMIT; BEGIN; \
     SAVEPOINT {savepoint}; SELECT 1/0";

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn recreated_runner_savepoint_name_documents_the_boundary() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "recreated", async |case| {
        for (output, returned) in [(1, Returned::Ok), (2, Returned::Rejection)] {
            let error = run_atomic(case.named, async |scope| {
                let failure = scope
                    .application(async |sql| {
                        let savepoint = case.savepoint().await;
                        let _ = sqlx::raw_sql(case.statement(RECREATE, &savepoint))
                            .execute(sql.executor())
                            .await;
                        returned.result(sqlx::Error::Protocol("rejected".into()))
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(failure, PgScopeError::Terminal(_)));
                Ok::<_, std::io::Error>(output)
            })
            .await
            .unwrap_err();
            let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
                result,
                cause: PgScopeLoss::Transaction(cause),
            }) = error
            else {
                panic!("a recreated savepoint name is no identification ({returned:?})");
            };
            assert_eq!(result.unwrap(), output);
            assert!(returned.caused(&cause), "{returned:?}: unexpected cause");
        }
        for (output, returned) in [(3, Returned::Ok), (4, Returned::Rejection)] {
            let error = run_atomic_fail_fast_with(case.named, &Policy, async |mut scope| {
                let failure = scope
                    .sql(async |sql| {
                        let savepoint = case.savepoint().await;
                        let _ = sqlx::raw_sql(case.statement(RECREATE, &savepoint))
                            .execute(sql.executor())
                            .await;
                        returned.result(Failure::Rejected("rejected"))
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(failure, Failure::Scope(_)));
                Ok(output)
            })
            .await
            .unwrap_err();
            let Failure::Completion(outcome) = error else {
                panic!("a recreated guard name is no identification ({returned:?})");
            };
            let PgAtomicUncertainty::ScopeLost {
                result,
                cause: PgScopeLoss::Transaction(cause),
            } = *outcome
            else {
                panic!("the replacement block stays unidentified ({returned:?})");
            };
            assert_eq!(result.unwrap(), output);
            assert!(returned.caused(&cause), "{returned:?}: unexpected cause");
        }
        require!(
            case.rows().await? == 4,
            "each body's own COMMIT published its write"
        )
    })
    .await;
    fixture.finish(body).await
}

#[derive(Clone, Copy, Debug)]
enum Returned {
    Ok,
    Rejection,
}

impl Returned {
    fn result<E>(self, rejection: E) -> std::result::Result<(), E> {
        match self {
            Self::Ok => Ok(()),
            Self::Rejection => Err(rejection),
        }
    }

    fn caused(self, cause: &PgTransactionError) -> bool {
        match self {
            Self::Ok => matches!(cause, PgTransactionError::Query(_)),
            Self::Rejection => matches!(cause, PgTransactionError::TransactionBoundaryLost),
        }
    }
}
