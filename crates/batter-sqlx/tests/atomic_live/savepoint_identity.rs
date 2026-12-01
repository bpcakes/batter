//! The runner's savepoints identify nothing by name. A body that removes the
//! runner's operation savepoint and returns `Ok` makes the runner's `RELEASE`
//! fail in the open original block; a body that commits, opens a replacement
//! and recreates a savepoint of the runner's name makes the rollback to that
//! name succeed. While the session can still answer, both stay uncertain: only
//! a continuity reading of the original transaction, or a failed connection,
//! allows never-submitted.
use super::commit_submission::Sessions;
use super::policy::{Failure, Policy};
use super::recovery_probe::{named_pool, runner_savepoint};
use super::*;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgTransactionError, run_atomic, run_atomic_fail_fast_with,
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

    // The named session's last statement: the runner's own savepoint.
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

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn released_operation_savepoint_after_success_stays_uncertain() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "released", async |case| {
        // The ordinary runner: the body releases its operation savepoint by
        // name and returns Ok. Validation reads the open original, and the
        // runner's RELEASE then fails while the session still answers.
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
            panic!("a missing operation savepoint stays uncertain after Ok");
        };
        assert!(Arc::ptr_eq(&cause, received.as_ref().unwrap()));
        assert!(matches!(*cause, PgTransactionError::Query(_)));
        // The fail-fast runner: a fast call keeps an application savepoint,
        // and a recoverable operation's body rolls back past its own one.
        let rewind = "ROLLBACK TO SAVEPOINT kept; INSERT INTO {table} VALUES (1)";
        let error = run_atomic_fail_fast_with(case.pool, &Policy, async |mut scope| {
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
                    sqlx::raw_sql(case.statement(rewind, ""))
                        .execute(sql.executor())
                        .await?;
                    Ok(())
                })
                .await?;
            Ok(8)
        })
        .await
        .unwrap_err();
        let Failure::Completion(outcome) = error else {
            panic!("a missing operation savepoint stays uncertain after Ok");
        };
        let PgAtomicUncertainty::ScopeLost {
            result: Err(Failure::Scope(failure)),
            cause: PgScopeLoss::Transaction(cause),
        } = *outcome
        else {
            panic!("the propagated scope failure and its cause are retained");
        };
        let PgScopeFailure::Transaction(received) = *failure else {
            panic!("the failed RELEASE ends the scope");
        };
        assert!(Arc::ptr_eq(&cause, &received));
        require!(
            case.rows().await? == 0,
            "neither original transaction committed"
        )
    })
    .await;
    fixture.finish(body).await
}

// The body commits, opens a replacement block, recreates a savepoint of the
// runner's name in it and then fails there, leaving the replacement aborted;
// the body swallows that error.
const RECREATE: &str = "INSERT INTO {table} VALUES (1); COMMIT; BEGIN; \
     SAVEPOINT {savepoint}; SELECT 1/0";

// Every runner exit that rolls back to the savepoint by name: the ordinary
// operation's validation and recovery, and the fail-fast guard's. After Ok the
// validation fails in the aborted block and the probe decides: its rollback to
// the recreated name succeeds, and only the reading after it shows the
// replacement. After a rejection, recovery rolls back to the recreated name
// and its own reading shows the replacement.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn recreated_runner_savepoint_identifies_nothing() -> Result {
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

// What the operation returns after its SQL.
#[derive(Clone, Copy, Debug)]
enum Returned {
    // Validation then runs in the aborted replacement block.
    Ok,
    // Savepoint recovery then rolls back to the recreated name.
    Rejection,
}

impl Returned {
    fn result<E>(self, rejection: E) -> std::result::Result<(), E> {
        match self {
            Self::Ok => Ok(()),
            Self::Rejection => Err(rejection),
        }
    }

    // The retained cause. After Ok it is the validation's native failure in the
    // aborted block, so the probe decided; after a rejection it is the change
    // that recovery's own reading found.
    fn caused(self, cause: &PgTransactionError) -> bool {
        match self {
            Self::Ok => matches!(cause, PgTransactionError::Query(_)),
            Self::Rejection => matches!(cause, PgTransactionError::TransactionBoundaryLost),
        }
    }
}
