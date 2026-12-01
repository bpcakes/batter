//! The one authorized rerun: only after a never-submitted first attempt whose
//! body did not reject, on a fresh session under the same live budget.
use super::commit_submission::{Sessions, end_session};
use super::*;
use batter_core::operation::{Interruption, OperationError};
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgRerunAuthorization, PgRerunOutcome, PgScopeError,
    PgScopeFailure, PgScopeLoss, PgScopedSql, run_atomic_profiled_rerun_in,
};
use sqlx::PgPool;
use std::sync::atomic::{AtomicUsize, Ordering};

type Outcome = PgRerunOutcome<i32, sqlx::Error>;

pub(super) async fn count(observer: &PgPool, table: &str) -> Result<i64> {
    Ok(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(observer)
            .await?,
    )
}

pub(super) async fn insert(
    sql: &mut PgScopedSql<'_>,
    table: &str,
    call: usize,
) -> std::result::Result<i32, sqlx::Error> {
    let value = i32::try_from(call).expect("small call count");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} VALUES ($1)"
    )))
    .bind(value)
    .execute(sql.executor())
    .await?;
    Ok(value)
}

// How a scripted attempt ends its session before COMMIT.
#[derive(Clone, Copy)]
enum Loss {
    // The body returns Ok; validation before COMMIT fails natively.
    BeforeValidation,
    // The next scope operation fails natively; the body propagates it.
    BeforeNextOperation,
}

// What one attempt does after its write.
#[derive(Clone, Copy)]
enum Attempt {
    // Returns its write.
    Completes,
    // Ends its own session from outside, as the loss says.
    Loses(Loss),
}

// One run's script: its first attempt and the one rerun the runner may make.
// Each run follows its own script, whatever earlier runs on the case did.
#[derive(Clone, Copy)]
struct Script {
    first: Attempt,
    rerun: Attempt,
}

// The run's attempts, numbered from one; the runner never makes a third.
pub(super) fn attempt<T: Copy>(index: usize, first: T, rerun: T) -> (usize, T) {
    match index {
        0 => (1, first),
        1 => (2, rerun),
        more => panic!("the runner made attempt {}", more + 1),
    }
}

pub(super) struct Case<'a> {
    pub(super) sessions: &'a Sessions,
    pub(super) table: &'a str,
    // Every invocation on this case, only to count them.
    pub(super) calls: &'a AtomicUsize,
}

impl Case<'_> {
    // Run the rerun runner once; each attempt writes its own number and then
    // does what the run's script says.
    async fn run(&self, script: Script) -> Outcome {
        let Self {
            sessions,
            table,
            calls,
        } = self;
        let attempts = AtomicUsize::new(0);
        run_atomic_profiled_rerun_in(
            &sessions.database,
            sessions.owner.context(),
            "rerun.case",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                let (number, action) = attempt(
                    attempts.fetch_add(1, Ordering::SeqCst),
                    script.first,
                    script.rerun,
                );
                let value = scope
                    .application(async |sql| insert(sql, table, number).await)
                    .await?;
                match action {
                    Attempt::Completes => {}
                    Attempt::Loses(loss) => {
                        let backend = scope.application(async |sql| pid(sql).await).await?;
                        end_session(&sessions.observer, backend)
                            .await
                            .expect("session ended");
                        match loss {
                            Loss::BeforeValidation => {}
                            Loss::BeforeNextOperation => {
                                scope.application(async |sql| pid(sql).await).await?;
                            }
                        }
                    }
                }
                Ok(value)
            },
        )
        .await
    }
}

pub(super) async fn with_case(
    fixture: &mut support::Fixture,
    name: &str,
    check: impl AsyncFnOnce(&Case<'_>) -> Result,
) -> Result {
    let table = format!("batter_rerun_{name}_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table}(id integer)"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let calls = AtomicUsize::new(0);
    let body = unwound(check(&Case {
        sessions: &sessions,
        table: &table,
        calls: &calls,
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
async fn rerun_runs_once_after_a_lost_session_and_keeps_first_evidence() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "once", async |case| {
        for (round, loss) in [Loss::BeforeValidation, Loss::BeforeNextOperation]
            .into_iter()
            .enumerate()
        {
            let before = case.calls.load(Ordering::SeqCst);
            let script = Script {
                first: Attempt::Loses(loss),
                rerun: Attempt::Completes,
            };
            let PgRerunOutcome::Rerun { first, outcome } = case.run(script).await else {
                panic!("a never-submitted first attempt reruns; round {round}");
            };
            assert_eq!(
                case.calls.load(Ordering::SeqCst),
                before + 2,
                "exactly one rerun"
            );
            assert!(matches!(outcome, Ok(2)), "the rerun's own write");
            match loss {
                Loss::BeforeValidation => assert!(first.result().is_ok()),
                Loss::BeforeNextOperation => {
                    assert!(matches!(first.result(), Err(PgScopeError::Terminal(_))));
                }
            }
            assert!(matches!(first.cause(), PgScopeLoss::Transaction(_)));
            assert_eq!(
                format!("{first:?}"),
                "PostgreSQL atomic workflow ended before COMMIT was submitted"
            );
        }
        let committed = count(&case.sessions.observer, case.table).await?;
        assert_eq!(committed, 2, "only each rerun's write committed");
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_outcome_is_final_after_a_second_lost_session() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "final", async |case| {
        let lost = Attempt::Loses(Loss::BeforeValidation);
        let outcome = case
            .run(Script {
                first: lost,
                rerun: lost,
            })
            .await;
        assert_eq!(case.calls.load(Ordering::SeqCst), 2, "no third attempt");
        let PgRerunOutcome::Rerun {
            first,
            outcome: Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(second))),
        } = outcome
        else {
            panic!("the rerun's own outcome is final");
        };
        assert!(matches!(first.result(), Ok(1)));
        assert!(matches!(second.result(), Ok(2)));
        assert_eq!(count(&case.sessions.observer, case.table).await?, 0);
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

// A first attempt whose outcome is final, never `CommitNotSubmitted`.
#[derive(Clone, Copy)]
enum Final {
    // Rejects while its transaction is live: acknowledged rollback.
    Rejection,
    // COMMIT is submitted and answered with an error: unconfirmed.
    DeferredConflict,
    // Ends its own transaction: an observed change, uncertain.
    RawRollback,
}

async fn final_first(case: &Case<'_>, first: Final) -> (Outcome, usize) {
    let calls = AtomicUsize::new(0);
    let statement = match first {
        Final::Rejection => "SELECT 1",
        Final::DeferredConflict => {
            "CREATE TEMP TABLE rerun_deferred(id integer UNIQUE DEFERRABLE INITIALLY DEFERRED); \
             INSERT INTO rerun_deferred VALUES (1), (1)"
        }
        Final::RawRollback => "ROLLBACK",
    };
    let outcome = run_atomic_profiled_rerun_in(
        &case.sessions.database,
        case.sessions.owner.context(),
        "rerun.final",
        PgRerunAuthorization::transaction_scoped_body(),
        async |scope| {
            calls.fetch_add(1, Ordering::SeqCst);
            let executed = scope
                .application(async |sql| {
                    sqlx::raw_sql(statement).execute(sql.executor()).await?;
                    Ok::<_, sqlx::Error>(())
                })
                .await;
            match (first, executed) {
                (Final::Rejection, Ok(())) => Err(PgScopeError::Application(
                    sqlx::Error::Protocol("domain rejection".into()),
                )),
                // The body catches the observed change and claims success.
                (Final::RawRollback, Err(PgScopeError::Terminal(_)))
                | (Final::DeferredConflict, Ok(())) => Ok(7),
                (_, other) => other.map(|()| 0),
            }
        },
    )
    .await;
    (outcome, calls.load(Ordering::SeqCst))
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_never_follows_rejection_unconfirmed_commit_or_transaction_change() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "final_first", async |case| {
        let (outcome, calls) = final_first(case, Final::Rejection).await;
        assert_eq!(calls, 1);
        assert!(matches!(
            outcome,
            PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::Rejected(_))))
        ));
        let (outcome, calls) = final_first(case, Final::DeferredConflict).await;
        assert_eq!(calls, 1);
        assert!(matches!(
            outcome,
            PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::Uncertain(
                PgAtomicUncertainty::CommitUnconfirmed { output: 7, .. }
            ))))
        ));
        let (outcome, calls) = final_first(case, Final::RawRollback).await;
        assert_eq!(calls, 1);
        assert!(matches!(
            outcome,
            PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::Uncertain(
                PgAtomicUncertainty::ScopeLost { result: Ok(7), .. }
            ))))
        ));
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_never_follows_a_body_that_committed_and_then_failed() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "self_commit", async |case| {
        let (sessions, table) = (case.sessions, case.table);
        let calls = AtomicUsize::new(0);
        // The assertion is false on purpose: the body commits on its own and
        // then fails. Savepoint recovery fails natively; the probe sees the
        // ended transaction, so the outcome is uncertain and never rerun.
        let outcome = run_atomic_profiled_rerun_in(
            &sessions.database,
            sessions.owner.context(),
            "rerun.self_commit",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                scope
                    .application(async |sql| {
                        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                            "INSERT INTO {table} VALUES (1); COMMIT"
                        )))
                        .execute(sql.executor())
                        .await?;
                        Err::<i32, _>(sqlx::Error::Protocol("failed after COMMIT".into()))
                    })
                    .await
            },
        )
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a self-committed body ran once"
        );
        let PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::Uncertain(
            PgAtomicUncertainty::ScopeLost {
                result: Err(PgScopeError::Terminal(PgScopeFailure::Recovery { recovery, .. })),
                cause: PgScopeLoss::Transaction(cause),
            },
        )))) = outcome
        else {
            panic!("an observed COMMIT by the body is final and uncertain");
        };
        assert!(std::sync::Arc::ptr_eq(&cause, &recovery));
        assert_eq!(
            count(&sessions.observer, table).await?,
            1,
            "one published write"
        );
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_never_follows_a_rejection_after_loss_or_an_ended_budget() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "budget", async |case| {
        let (sessions, table) = (case.sessions, case.table);
        let calls = AtomicUsize::new(0);
        // The body turns the loss into its own rejection: final.
        let outcome = run_atomic_profiled_rerun_in(
            &sessions.database,
            sessions.owner.context(),
            "rerun.rejected",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                scope
                    .application(async |sql| insert(sql, table, 1).await)
                    .await?;
                let backend = scope.application(async |sql| pid(sql).await).await?;
                end_session(&sessions.observer, backend)
                    .await
                    .expect("session ended");
                match scope.application(async |sql| pid(sql).await).await {
                    Err(PgScopeError::Terminal(_)) => Err(PgScopeError::Application(
                        sqlx::Error::Protocol("rejected after loss".into()),
                    )),
                    other => other,
                }
            },
        )
        .await;
        assert_eq!(calls.swap(0, Ordering::SeqCst), 1);
        let PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(
            first,
        )))) = outcome
        else {
            panic!("a rejection keeps the never-submitted outcome final");
        };
        assert!(matches!(first.result(), Err(PgScopeError::Application(_))));
        // A cancelled budget refuses even the first attempt.
        let cancelled =
            batter_core::operation::OperationOwner::new(std::time::Duration::from_secs(5))?;
        cancelled.cancel();
        let outcome = run_atomic_profiled_rerun_in(
            &sessions.database,
            cancelled.context(),
            "rerun.cancelled",
            PgRerunAuthorization::transaction_scoped_body(),
            async |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok::<_, PgScopeError<sqlx::Error>>(0)
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            outcome,
            PgRerunOutcome::Single(Err(OperationError::Interrupted(Interruption::Cancelled)))
        ));
        assert_eq!(count(&sessions.observer, table).await?, 0);
        Ok(())
    })
    .await;
    fixture.finish(body).await
}
