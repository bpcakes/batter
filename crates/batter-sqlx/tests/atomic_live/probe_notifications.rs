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

#[derive(Clone, Copy, Debug)]
enum Failed {
    Propagated,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Notifying {
    Running,
    Stopped,
}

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

fn observed(phase: &watch::Receiver<Notifying>) -> Notifying {
    match phase.has_changed() {
        Ok(_) => *phase.borrow(),
        Err(_) => Notifying::Stopped,
    }
}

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

async fn listening_rounds(case: &Case<'_>, notifier: &tokio::sync::Mutex<PgConnection>) -> Result {
    let escape = case.statement("LISTEN {channel}; INSERT INTO {table} VALUES (1); COMMIT");
    let notify = format!("NOTIFY {}", case.channel);
    let synced = AtomicUsize::new(0);
    for round in 0..20 {
        let error = run_atomic(case.pool, async |scope| {
            let _ = scope
                .application(async |sql| {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                        .execute(sql.executor())
                        .await?;
                    // Commit an external NOTIFY while this session is actively listening, before recovery/probe.
                    sqlx::raw_sql(sqlx::AssertSqlSafe(notify.clone()))
                        .execute(&mut *notifier.lock().await)
                        .await?;
                    synced.fetch_add(1, Ordering::SeqCst);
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
                        sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                            .execute(sql.executor())
                            .await?;
                        sqlx::raw_sql(sqlx::AssertSqlSafe(notify.clone()))
                            .execute(&mut *notifier.lock().await)
                            .await?;
                        synced.fetch_add(1, Ordering::SeqCst);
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
    assert_eq!(
        synced.load(Ordering::SeqCst),
        30,
        "one synchronized NOTIFY per round"
    );
    assert_eq!(case.rows().await?, 30, "one published write per body run");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires disposable PostgreSQL 18"]
async fn notifications_from_other_sessions_keep_a_committed_body_uncertain() -> Result {
    let mut fixture = fixture().await?;
    let url = support::live_url("DATABASE_URL", "live checks require DATABASE_URL")?;
    let body = with_case(&mut fixture, "others", async |case| {
        let notifier = tokio::sync::Mutex::new(PgConnection::connect(&url).await?);
        let notifiers = Notifiers::start(&url, case.channel, 3);
        let rounds = unwound(listening_rounds(case, &notifier)).await;
        let closed = notifier.into_inner().close().await.map_err(Into::into);
        let (sent, stopped) = notifiers.stop().await;
        let rounds = support::combine(rounds, closed);
        let rounds = support::combine(rounds, stopped);
        support::combine(rounds, require!(sent > 0, "notifiers sent nothing"))
    })
    .await;
    fixture.finish(body).await
}
