//! Asynchronous notifications during the continuity probe. SQLx 0.9.1 drops
//! unbuffered `NotificationResponse` messages while reading query replies;
//! these live checks verify that self- and peer-delivered notifications during
//! a probe never cause a body that committed its own work to be classified as
//! never-submitted or rerun. Unresolved probe errors on the wire are covered
//! directly by the offline wire-peer tests in `tests/offline/atomic_probe.rs`.
use super::commit_submission::Sessions;
use super::*;
use batter_core::BoxError;
use batter_core::operation::OperationError;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgRerunAuthorization, PgRerunOutcome, PgScopeError,
    run_atomic, run_atomic_profiled_rerun_in,
};
use sqlx::{Connection, PgConnection, PgPool};
use std::sync::atomic::{AtomicUsize, Ordering};
use support::require;
use tokio::{sync::watch, task::JoinHandle};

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
        // that block; the server delivers the notification before
        // ReadyForQuery, which SQLx 0.9.1 drops before acknowledging ROLLBACK.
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

// The one state notifier sessions share.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Notifying {
    Running,
    Stopped,
}

// Notifier sessions. The only exit stops all of them before joining each, so
// no worker can be joined while still told to run.
struct Notifiers {
    phase: watch::Sender<Notifying>,
    workers: Vec<JoinHandle<Result<u64>>>,
}

impl Notifiers {
    fn start(url: &str, channel: &str, count: usize) -> Self {
        let (phase, _) = watch::channel(Notifying::Running);
        let workers = (0..count)
            .map(|_| {
                let worker = notify_until(url.to_owned(), channel.to_owned(), phase.subscribe());
                tokio::spawn(worker)
            })
            .collect();
        Self { phase, workers }
    }

    // Every worker's own failure, a panic's join error included, is kept.
    async fn stop(self) -> (u64, Result) {
        self.phase.send_replace(Notifying::Stopped);
        let mut sent = 0;
        let mut stopped = Ok(());
        for worker in self.workers {
            let joined = match worker.await {
                Ok(Ok(count)) => {
                    sent += count;
                    Ok(())
                }
                Ok(Err(error)) => Err(error),
                Err(error) => Err(BoxError::from(error)),
            };
            stopped = support::combine(stopped, joined);
        }
        (sent, stopped)
    }
}

// The phase a worker observes: a group dropped without stopping stops it too.
fn observed(phase: &watch::Receiver<Notifying>) -> Notifying {
    match phase.has_changed() {
        Ok(_) => *phase.borrow(),
        Err(_) => Notifying::Stopped,
    }
}

// Notify the channel from a separate session until the group stops.
async fn notify_until(
    url: String,
    channel: String,
    phase: watch::Receiver<Notifying>,
) -> Result<u64> {
    let mut connection = PgConnection::connect(&url).await?;
    let statement = format!("NOTIFY {channel}");
    let mut sent = 0;
    while observed(&phase) == Notifying::Running {
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement.clone()))
            .execute(&mut connection)
            .await?;
        sent += 1;
    }
    connection.close().await?;
    Ok(sent)
}

// The body commits on its own and listens while other sessions notify,
// ensuring interleaved notifications during the probe keep the outcome
// uncertain rather than never-submitted.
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
    let url = support::live_url("DATABASE_URL", "live checks require DATABASE_URL")?;
    let body = with_case(&mut fixture, "others", async |case| {
        let notifiers = Notifiers::start(&url, case.channel, 3);
        let rounds = unwound(listening_rounds(case)).await;
        let (sent, stopped) = notifiers.stop().await;
        let rounds = support::combine(rounds, stopped);
        support::combine(rounds, require!(sent > 0, "notifiers sent nothing"))
    })
    .await;
    fixture.finish(body).await
}
