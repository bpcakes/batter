//! Decision reads on PostgreSQL 18, always on a profiled pool: one statement,
//! nothing after it on its session, and no pool return. SQLx's own statement
//! events list what each read executed; `pg_stat_activity` shows the retired
//! backend's last statement until it ends; pool size and a later backend show
//! the connection never returned; a raw transaction left on the pool is rolled
//! back before a decision reuses its session.
use super::{
    fixture,
    support::{Fixture, OBSERVE, Result, bounded, require},
};
use batter_core::{
    cleanup::{CleanupBudget, CleanupStack},
    operation::{Interruption, OperationOwner},
};
use batter_sqlx::{
    PgDecisionError, PgDecisionRead, PgDecisionStage, PgProfiledPool, PgSessionProfile,
    PgSessionTimeouts, pool_in,
};
use sqlx::{
    AssertSqlSafe, PgConnection, Row,
    postgres::{PgPoolOptions, PgRow},
};
use std::{
    fmt::Debug,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

const PID: &str = "SELECT pg_backend_pid()";
const LOCK: &str = "SELECT pg_advisory_lock($1)";
const BUDGET: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct Statements(Arc<Mutex<Vec<String>>>);

impl<S: Subscriber> Layer<S> for Statements {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            let mut sql = Sql::default();
            event.record(&mut sql);
            self.0.lock().unwrap().push(sql.text());
        }
    }
}

// SQLx logs a short summary and, when that abbreviates it, the full statement.
#[derive(Default)]
struct Sql {
    summary: String,
    statement: String,
}

impl Sql {
    fn text(self) -> String {
        match self.statement.trim() {
            "" => self.summary,
            statement => statement.to_owned(),
        }
    }
}

impl Visit for Sql {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "summary" => value.clone_into(&mut self.summary),
            "db.statement" => value.clone_into(&mut self.statement),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if matches!(field.name(), "summary" | "db.statement") {
            let text = format!("{value:?}");
            self.record_str(field, text.trim_matches('"'));
        }
    }
}

/// Every statement SQLx executed while `future` ran, in order.
async fn statements<T>(future: impl Future<Output = T>) -> (T, Vec<String>) {
    let statements = Statements::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(statements.clone()));
    let future = tracing::dispatcher::with_default(&dispatch, || {
        batter_core::telemetry::with_current_dispatch(future)
    });
    let output = future.await;
    let executed = statements.0.lock().unwrap().clone();
    (output, executed)
}

/// While the retired backend remains visible it is idle and its last statement
/// is `sql`, so nothing ran after the decision on that session; then it ends.
/// The backend usually ends before the first observation; the count is printed.
async fn last_statement_then_gone(observer: &mut PgConnection, pid: i32, sql: &str) -> Result {
    let deadline = Instant::now() + OBSERVE;
    let mut visible = 0_u32;
    loop {
        let session: Option<(String, String)> = bounded(
            sqlx::query_as("SELECT state, query FROM pg_stat_activity WHERE pid = $1")
                .bind(pid)
                .fetch_optional(&mut *observer),
        )
        .await??;
        let Some((state, query)) = session else {
            eprintln!("decision_backend_ended visible_observations={visible}");
            return Ok(());
        };
        require!(
            state == "idle" && query == sql,
            "the retired session ran nothing after its decision"
        )?;
        visible += 1;
        require!(Instant::now() < deadline, "the retired session did not end")?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn waiting_backend(observer: &mut PgConnection, excluded: &[i32]) -> Result<i32> {
    let deadline = Instant::now() + OBSERVE;
    loop {
        let pid: Option<i32> = bounded(
            sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                 AND query = $1 AND pid <> ALL($2) AND pid <> pg_backend_pid()",
            )
            .bind(LOCK)
            .bind(excluded)
            .fetch_optional(&mut *observer),
        )
        .await??;
        if let Some(pid) = pid {
            return Ok(pid);
        }
        require!(
            Instant::now() < deadline,
            "the decision did not reach the server lock"
        )?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A one-connection profiled pool on the fixture's database, closed through its
/// registered cleanup; all four server timeouts are disabled.
fn profiled(fixture: &Fixture) -> Result<(CleanupStack, PgProfiledPool)> {
    let options = fixture.pool.connect_options();
    let login = options.get_username();
    let timeouts = PgSessionTimeouts::disabled();
    let profile = PgSessionProfile::new(login, login, vec!["public".into()], timeouts)?;
    let mut cleanup = CleanupStack::new();
    let database = pool_in(
        cleanup.reserve("decision.pool")?,
        PgPoolOptions::new().max_connections(1),
        (*options).clone(),
        profile,
    )?;
    Ok((cleanup, database))
}

async fn close(cleanup: CleanupStack) -> Result {
    let second = Duration::from_secs(1);
    let budget = CleanupBudget::new(second, second, second)?;
    require!(cleanup.close(budget).await.is_success(), "pool cleanup")
}

/// The decision was the last statement SQLx executed, and the only time it ran;
/// whatever precedes it is the profiled pool's acquisition work.
fn decided_last(executed: &[String], sql: &str) -> bool {
    executed.last().map(String::as_str) == Some(sql)
        && executed
            .iter()
            .filter(|statement| *statement == sql)
            .count()
            == 1
}

fn code(error: &PgDecisionError) -> Option<String> {
    match error {
        PgDecisionError::Statement(failure) => failure
            .native()
            .as_database_error()
            .and_then(|error| error.code().map(Into::into)),
        _ => None,
    }
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_retires_after_success_failure_and_completion_poll_cancellation() -> Result {
    let mut fixture = fixture().await?;
    let body = async {
        let (cleanup, database) = profiled(&fixture)?;
        let pool = database.pool();
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.live");
        let (first, executed) =
            statements(read()?.fetch_one(sqlx::query_scalar::<_, i32>(PID))).await;
        let first = first?;
        require!(decided_last(&executed, PID), "nothing follows the decision")?;
        require!(pool.size() == 0, "success never returns the connection")?;
        last_statement_then_gone(&mut fixture.observer, first, PID).await?;
        let pooled: i32 = bounded(sqlx::query_scalar(PID).fetch_one(pool)).await??;
        require!(pooled != first, "a later acquisition gets a new backend")?;
        let failing = "SELECT 1 / 0";
        let (failed, executed) =
            statements(read()?.fetch_one(sqlx::query_scalar::<_, i32>(failing))).await;
        let failed = failed.unwrap_err();
        require!(
            code(&failed).as_deref() == Some("22012"),
            "native cause retained"
        )?;
        require!(
            decided_last(&executed, failing) && pool.size() == 0,
            "failure retires at once"
        )?;
        // The idle pooled backend was acquired and retired after its failed statement.
        last_statement_then_gone(&mut fixture.observer, pooled, failing).await?;
        let two = read()?
            .execute(sqlx::query("SELECT 1; SELECT 2"))
            .await
            .unwrap_err();
        require!(
            code(&two).as_deref() == Some("42601"),
            "one command per statement"
        )?;
        let cancelled = OperationOwner::new(BUDGET)?;
        let retained =
            PgDecisionRead::within(&database, cancelled.context(), BUDGET, "decision.retain")?
                .fetch_one(sqlx::query(PID).map(|row: PgRow| {
                    cancelled.cancel();
                    row.get::<i32, _>(0)
                }))
                .await?;
        require!(
            cancelled.context().check() == Err(Interruption::Cancelled),
            "the result was observed in the cancelling poll"
        )?;
        last_statement_then_gone(&mut fixture.observer, retained, PID).await?;
        fixture.retired.extend([first, pooled, retained]);
        close(cleanup).await
    }
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_runs_under_the_verified_profile_and_retires() -> Result {
    let mut fixture = fixture().await?;
    let body = async {
        let options = fixture.pool.connect_options();
        let login = options.get_username();
        let timeouts = PgSessionTimeouts::new(
            Duration::from_secs(7),
            Duration::from_secs(3),
            Duration::from_secs(11),
            Duration::from_secs(13),
        )?;
        let profile = PgSessionProfile::new(login, login, vec!["public".into()], timeouts)?
            .with_setting("app.decision", "profiled")?;
        let mut cleanup = batter_core::cleanup::CleanupStack::new();
        let database = batter_sqlx::pool_in(
            cleanup.reserve("decision.pool")?,
            PgPoolOptions::new().max_connections(1),
            (*options).clone(),
            profile,
        )?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let observe = "SELECT pg_backend_pid(), current_user::text, current_schema()::text, \
            current_setting('statement_timeout'), current_setting('app.decision')";
        let read = PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.profile")?;
        let (observed, executed) =
            statements(read.fetch_one(sqlx::query(observe).map(|row: PgRow| {
                let text = |index: usize| row.get::<String, _>(index);
                (row.get::<i32, _>(0), [text(1), text(2), text(3), text(4)])
            })))
            .await;
        let (pid, settings) = observed?;
        require!(
            settings == [login, "public", "7s", "profiled"],
            "the statement ran under the verified profile"
        )?;
        require!(
            decided_last(&executed, observe),
            "profile setup precedes the decision; nothing follows it"
        )?;
        require!(
            database.pool().size() == 0,
            "the profiled connection retired"
        )?;
        last_statement_then_gone(&mut fixture.observer, pid, observe).await?;
        let read = PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.profile")?;
        let next = read.fetch_one(sqlx::query_scalar::<_, i32>(PID)).await?;
        require!(
            next != pid,
            "every decision read uses a new profiled session"
        )?;
        fixture.retired.extend([pid, next]);
        let second = Duration::from_secs(1);
        let budget = batter_core::cleanup::CleanupBudget::new(second, second, second)?;
        require!(cleanup.close(budget).await.is_success(), "pool cleanup")?;
        Ok(())
    }
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_interruptions_report_their_stage_and_retire() -> Result {
    let mut fixture = fixture().await?;
    let body = async {
        let (cleanup, database) = profiled(&fixture)?;
        let pool = database.pool();
        let mut held = bounded(pool.acquire()).await??;
        let owner = OperationOwner::new(Duration::from_secs(10))?;
        let mut waiting = Box::pin(
            PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.acquire")?
                .fetch_one(sqlx::query_scalar::<_, i32>(PID)),
        );
        require!(futures_util::poll!(&mut waiting).is_pending(), "acquisition waits")?;
        owner.cancel();
        let error = waiting.await.unwrap_err();
        require!(
            matches!(error, PgDecisionError::Interrupted { reason: Interruption::Cancelled, stage: PgDecisionStage::Acquisition }),
            "interrupted while acquiring"
        )?;
        let _: i32 = bounded(sqlx::query_scalar(PID).fetch_one(&mut *held)).await??;
        drop(held);
        for reason in [Interruption::Cancelled, Interruption::DeadlineExceeded] {
            let owner = OperationOwner::new(Duration::from_secs(10))?;
            let budget = match reason {
                Interruption::Cancelled => BUDGET,
                Interruption::DeadlineExceeded => Duration::from_secs(1),
            };
            let mut blocked = Box::pin(
                PgDecisionRead::within(&database, owner.context(), budget, "decision.blocked")?
                    .execute(sqlx::query(LOCK).bind(fixture.key)),
            );
            let pid = tokio::select! {
                result = &mut blocked => panic!("the decision did not block: {result:?}"),
                pid = waiting_backend(&mut fixture.observer, &fixture.retired) => pid?,
            };
            if reason == Interruption::Cancelled {
                owner.cancel();
            }
            let error = blocked.await.unwrap_err();
            require!(
                matches!(error, PgDecisionError::Interrupted { reason: actual, stage: PgDecisionStage::Statement } if actual == reason),
                "interrupted during the statement"
            )?;
            require!(pool.size() == 0, "interruption retires at once")?;
            // Retirement is local: the server still runs the interrupted statement.
            fixture.blocked(pid).await?;
            fixture.retired.push(pid);
        }
        let next: i32 = bounded(sqlx::query_scalar(PID).fetch_one(pool)).await??;
        require!(!fixture.retired.contains(&next), "a retired backend was reused")?;
        // Local close completes while the retired sessions still wait on the lock.
        close(cleanup).await?;
        for pid in fixture.retired.clone() {
            fixture.blocked(pid).await?;
        }
        Ok(())
    }
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_after_an_abandoned_raw_transaction_commits_and_sees_no_stale_rows() -> Result
{
    let mut fixture = fixture().await?;
    let table = format!("public.batter_decision_{}", fixture.key);
    let create = format!("CREATE TABLE {table}(marker text PRIMARY KEY, backend integer NOT NULL)");
    bounded(sqlx::raw_sql(AssertSqlSafe(create)).execute(&mut fixture.observer)).await??;
    let body = async {
        let (cleanup, database) = profiled(&fixture)?;
        // Through the native escape hatch, leave a raw transaction holding an
        // uncommitted write on the pool's only session, then return it.
        let mut abandoned = bounded(database.pool().acquire()).await??;
        let stale: i32 = sqlx::query_scalar(PID).fetch_one(&mut *abandoned).await?;
        let write = format!("BEGIN; INSERT INTO {table} VALUES ('stale', pg_backend_pid())");
        sqlx::raw_sql(AssertSqlSafe(write))
            .execute(&mut *abandoned)
            .await?;
        drop(abandoned);
        bounded(async {
            while database.pool().num_idle() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let decide = format!(
            "INSERT INTO {table} SELECT 'decided', pg_backend_pid() \
             WHERE NOT EXISTS (SELECT 1 FROM {table} WHERE marker = 'stale')"
        );
        let decided = PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.reset")?
            .execute(sqlx::query(AssertSqlSafe(decide)))
            .await?;
        require!(
            decided.rows_affected() == 1,
            "the decision saw no stale row"
        )?;
        require!(
            database.pool().size() == 0,
            "the decision retired its session"
        )?;
        let read = format!("SELECT marker, backend FROM {table} ORDER BY marker");
        let rows: Vec<(String, i32)> =
            bounded(sqlx::query_as(AssertSqlSafe(read)).fetch_all(&mut fixture.observer)).await??;
        require!(
            rows == [("decided".to_owned(), stale)],
            "the decision committed on the reset session; the stale write never did"
        )?;
        fixture.retired.push(stale);
        close(cleanup).await
    }
    .await;
    let drop_table = format!("DROP TABLE {table}");
    let dropped = bounded(sqlx::raw_sql(AssertSqlSafe(drop_table)).execute(&mut fixture.observer))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into));
    // A body failure stays the reported cause; otherwise a failed drop is.
    fixture.finish(body.and(dropped)).await
}
