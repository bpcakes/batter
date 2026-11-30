//! Asynchronous notifications during the continuity probe. A probe statement
//! the server executed can still end in a client error when a notification
//! reaches a connection without a listener buffer, and a stale error response
//! can stand in for a statement never sent. Neither is evidence that nothing
//! can answer, so a body that committed its own work stays uncertain.
use super::commit_submission::Sessions;
use super::*;
use batter_core::operation::OperationError;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgRerunAuthorization, PgRerunOutcome, PgScopeError,
    run_atomic, run_atomic_profiled_rerun_in,
};
use sqlx::{Connection, PgConnection, PgPool};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use support::require;

struct Case<'a> {
    pool: &'a PgPool,
    sessions: &'a Sessions,
    table: &'a str,
    channel: &'a str,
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

    fn statement(&self, template: &str) -> String {
        template
            .replace("{table}", self.table)
            .replace("{channel}", self.channel)
    }
}

async fn with_case(
    fixture: &mut support::Fixture,
    name: &str,
    check: impl AsyncFnOnce(&Case<'_>) -> Result,
) -> Result {
    let table = format!("batter_notify_{name}_{}", fixture.key);
    let channel = format!("batter_notify_{name}_{}", fixture.key);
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
        channel: &channel,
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

// What the operation does with its own failed statement.
#[derive(Clone, Copy, Debug)]
enum Failed {
    // Returns it: savepoint recovery then fails.
    Propagated,
    // Hides it and returns Ok: validation then fails.
    Swallowed,
}

fn uncertain<T, E>(error: &PgAtomicError<T, E>) -> bool {
    matches!(
        error,
        PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost { .. })
    )
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn self_notification_after_body_commit_stays_uncertain() -> Result {
    let mut fixture = fixture().await?;
    let body = with_case(&mut fixture, "self", async |case| {
        // The body commits, then queues a notification to its own session
        // behind a failed replacement block. The probe's final ROLLBACK ends
        // that block; the server executes it and sends the notification before
        // ReadyForQuery, which SQLx reports as a protocol error.
        let escape = case.statement(
            "LISTEN {channel}; INSERT INTO {table} VALUES (1); COMMIT; \
             BEGIN; NOTIFY {channel}; COMMIT; BEGIN; SELECT 1/0",
        );
        for failed in [Failed::Propagated, Failed::Swallowed] {
            let error = run_atomic(case.pool, async |scope| {
                let failure = scope
                    .application(async |sql| {
                        let executed = sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                            .execute(sql.executor())
                            .await;
                        // Either way the probe runs afterwards.
                        match failed {
                            Failed::Propagated => executed.map(|_| ()),
                            Failed::Swallowed => Ok(()),
                        }
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(failure, PgScopeError::Terminal(_)));
                Ok::<_, std::io::Error>(1)
            })
            .await
            .unwrap_err();
            assert!(
                uncertain(&error),
                "a session that answered is not proof that nothing can ({failed:?})"
            );
        }
        assert_eq!(case.rows().await?, 2, "each body published its write");
        // The rerun entry point therefore runs such a body once.
        let calls = AtomicUsize::new(0);
        let outcome = run_atomic_profiled_rerun_in(
            &case.sessions.database,
            case.sessions.owner.context(),
            "probe.self_notification",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                scope
                    .application(async |sql| {
                        sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                            .execute(sql.executor())
                            .await?;
                        Ok::<i32, sqlx::Error>(1)
                    })
                    .await
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "never run twice");
        let PgRerunOutcome::Single(Err(OperationError::Failed(error))) = outcome else {
            panic!("a single, final attempt");
        };
        assert!(uncertain(&error));
        assert_eq!(case.rows().await?, 3, "one more published write, not two");
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

// Notify the channel from a separate session until stopped.
async fn notify_until(url: String, channel: String, stop: Arc<AtomicBool>) -> Result<u64> {
    let mut connection = PgConnection::connect(&url).await?;
    let statement = format!("NOTIFY {channel}");
    let mut sent = 0;
    while !stop.load(Ordering::Relaxed) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement.clone()))
            .execute(&mut connection)
            .await?;
        sent += 1;
    }
    connection.close().await?;
    Ok(sent)
}

// The body commits on its own and listens while other sessions notify. Any
// probe statement can then meet a notification, or a stale error response
// left by one, and never reach the server at all.
async fn listening_rounds(case: &Case<'_>) -> Result {
    let escape = case.statement("LISTEN {channel}; INSERT INTO {table} VALUES (1); COMMIT");
    for round in 0..20 {
        let error = run_atomic(case.pool, async |scope| {
            let _ = scope
                .application(async |sql| {
                    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                        .execute(sql.executor())
                        .await;
                    Err::<(), _>(sqlx::Error::Protocol("rejected after COMMIT".into()))
                })
                .await;
            Ok::<_, std::io::Error>(round)
        })
        .await
        .unwrap_err();
        assert!(uncertain(&error), "round {round}: never never-submitted");
    }
    for round in 0..10 {
        let calls = AtomicUsize::new(0);
        let outcome = run_atomic_profiled_rerun_in(
            &case.sessions.database,
            case.sessions.owner.context(),
            "probe.listening",
            PgRerunAuthorization::transaction_scoped_body(),
            async |scope| {
                calls.fetch_add(1, Ordering::SeqCst);
                scope
                    .application(async |sql| {
                        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                            .execute(sql.executor())
                            .await;
                        Err::<i32, _>(sqlx::Error::Protocol("failed after COMMIT".into()))
                    })
                    .await
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "round {round}: run once");
        let PgRerunOutcome::Single(Err(OperationError::Failed(error))) = outcome else {
            panic!("round {round}: a single, final attempt");
        };
        assert!(uncertain(&error), "round {round}");
    }
    assert_eq!(case.rows().await?, 30, "one published write per body run");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires disposable PostgreSQL 18"]
async fn notifications_from_other_sessions_keep_a_committed_body_uncertain() -> Result {
    let mut fixture = fixture().await?;
    let url = std::env::var("DATABASE_URL")?;
    let body = with_case(&mut fixture, "others", async |case| {
        let stop = Arc::new(AtomicBool::new(false));
        let notifiers: Vec<_> = (0..3)
            .map(|_| {
                let task = notify_until(url.clone(), case.channel.to_owned(), Arc::clone(&stop));
                tokio::spawn(task)
            })
            .collect();
        let rounds = unwound(listening_rounds(case)).await;
        stop.store(true, Ordering::Relaxed);
        let mut sent = 0;
        let mut stopped = Ok(());
        for notifier in notifiers {
            match notifier.await {
                Ok(Ok(count)) => sent += count,
                Ok(Err(error)) => stopped = Err(error),
                Err(_) => stopped = Err(std::io::Error::other("notifier panicked").into()),
            }
        }
        let rounds = support::combine(rounds, stopped);
        support::combine(rounds, require!(sent > 0, "notifiers sent nothing"))
    })
    .await;
    fixture.finish(body).await
}
