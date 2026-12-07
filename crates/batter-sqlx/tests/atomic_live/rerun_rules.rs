use super::commit_submission::end_session;
use super::rerun::{Case, attempt, count, insert, with_case};
use super::*;
use batter_core::operation::{OperationError, OperationOwner};
use batter_sqlx::{
    PgAtomicError, PgRerunAuthorization, PgRerunOutcome, PgScopeError, PgScopeFailure,
    run_atomic_profiled_rerun_in,
};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

#[derive(Debug)]
enum Charge {
    Rejected,
    Sql,
}

impl From<sqlx::Error> for Charge {
    fn from(_: sqlx::Error) -> Self {
        Self::Sql
    }
}

#[derive(Clone, Copy)]
enum Returned {
    Propagated,
    AsApplication,
}

#[derive(Clone, Copy)]
enum Attempt {
    LosesAndRejects,
    Completes,
}

async fn charge(case: &Case<'_>, returned: Returned) -> PgRerunOutcome<i32, Charge> {
    let Case {
        sessions,
        table,
        calls,
    } = case;
    let attempts = AtomicUsize::new(0);
    run_atomic_profiled_rerun_in(
        &sessions.database,
        sessions.owner.context(),
        "rerun.charge",
        PgRerunAuthorization::transaction_scoped_body(),
        async |scope| {
            calls.fetch_add(1, Ordering::SeqCst);
            let (number, action) = attempt(
                attempts.fetch_add(1, Ordering::SeqCst),
                Attempt::LosesAndRejects,
                Attempt::Completes,
            );
            let charged = scope
                .application(async |sql| {
                    let value = insert(sql, table, number).await?;
                    match action {
                        Attempt::LosesAndRejects => {
                            let backend = pid(sql).await?;
                            end_session(&sessions.observer, backend)
                                .await
                                .expect("session ended");
                            Err(Charge::Rejected)
                        }
                        Attempt::Completes => Ok(value),
                    }
                })
                .await;
            match (returned, charged) {
                (
                    Returned::AsApplication,
                    Err(PgScopeError::Terminal(PgScopeFailure::Recovery {
                        application: Charge::Rejected,
                        ..
                    })),
                ) => Err(PgScopeError::Application(Charge::Rejected)),
                (_, other) => other,
            }
        },
    )
    .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_follows_a_propagated_recovery_loss_after_an_operation_rejection() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "propagated", async |case| {
        let outcome = charge(case, Returned::Propagated).await;
        assert_eq!(case.calls.load(Ordering::SeqCst), 2, "exactly one rerun");
        let PgRerunOutcome::Rerun {
            first,
            outcome: Ok(2),
        } = outcome
        else {
            panic!("a propagated recovery loss is rerun");
        };
        assert!(matches!(
            first.result(),
            Err(PgScopeError::Terminal(PgScopeFailure::Recovery {
                application: Charge::Rejected,
                ..
            }))
        ));
        let committed = count(&case.sessions.observer, case.table).await?;
        assert_eq!(committed, 1, "only the rerun's write committed");
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_never_follows_an_operation_rejection_returned_as_application() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "kept", async |case| {
        let outcome = charge(case, Returned::AsApplication).await;
        assert_eq!(case.calls.load(Ordering::SeqCst), 1, "no rerun");
        let PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(
            first,
        )))) = outcome
        else {
            panic!("a returned rejection is final");
        };
        assert!(matches!(
            first.result(),
            Err(PgScopeError::Application(Charge::Rejected))
        ));
        let committed = count(&case.sessions.observer, case.table).await?;
        assert_eq!(committed, 0, "the first attempt committed nothing");
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn rerun_never_follows_a_budget_ended_during_the_first_attempt() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "budget_ended", async |case| {
        let Case {
            sessions,
            table,
            calls,
        } = case;
        let budget = OperationOwner::new(Duration::from_secs(30))?;
        let outcome = run_atomic_profiled_rerun_in(
            &sessions.database,
            budget.context(),
            "rerun.budget",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                let value = scope
                    .application(async |sql| insert(sql, table, 1).await)
                    .await?;
                let backend = scope.application(async |sql| pid(sql).await).await?;
                end_session(&sessions.observer, backend)
                    .await
                    .expect("session ended");
                let lost = scope.application(async |sql| pid(sql).await).await;
                assert!(matches!(lost, Err(PgScopeError::Terminal(_))));
                budget.cancel();
                Ok(value)
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no rerun");
        let PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(
            first,
        )))) = outcome
        else {
            panic!("an ended budget keeps the never-submitted outcome final");
        };
        assert!(matches!(first.result(), Ok(1)));
        assert_eq!(count(&sessions.observer, table).await?, 0);
        Ok(())
    })
    .await;
    fixture.finish(body).await
}
