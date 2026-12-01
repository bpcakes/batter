//! Decision reads on PostgreSQL 18, always on a profiled pool: one statement,
//! nothing after it on its session, and no pool return. SQLx's own statement
//! events list what each read executed; `pg_stat_activity` shows the retired
//! backend's last statement until it ends; pool size and a later backend show
//! the connection never returned. Table-writing cases are in `decision_table`.
//! Like every live decision case, these run through `decision_case`, on a
//! profiled pool whose search path is `public`.
use super::{
    decision_schema::decision_case,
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
    PgConnection, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions, PgRow},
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

/// While the retired backend remains visible, check the prefix of `sql` its
/// activity buffer can hold. The SQLx event assertion covers the full text.
/// Its state is not checked: SQLx returns a statement error as soon as
/// the server reports it, before the server's ReadyForQuery, so the backend can
/// still be `active` when first observed. It usually ends before the first
/// observation; the count is printed.
pub(super) async fn last_statement_then_gone(
    observer: &mut PgConnection,
    pid: i32,
    sql: &str,
) -> Result {
    // pg_settings reports this limit in bytes, including the terminating NUL.
    let bytes: i32 = bounded(
        sqlx::query_scalar(
            "SELECT setting::int FROM pg_catalog.pg_settings WHERE name = 'track_activity_query_size'",
        )
        .fetch_one(&mut *observer),
    )
    .await??;
    let expected = &sql[..sql.floor_char_boundary(usize::try_from(bytes - 1)?)];
    let deadline = Instant::now() + OBSERVE;
    let mut visible = 0_u32;
    loop {
        let query: Option<String> = bounded(
            sqlx::query_scalar("SELECT query FROM pg_stat_activity WHERE pid = $1")
                .bind(pid)
                .fetch_optional(&mut *observer),
        )
        .await??;
        let Some(query) = query else {
            eprintln!("decision_backend_ended visible_observations={visible}");
            return Ok(());
        };
        require!(
            query == expected,
            "the retired session ran nothing after its decision"
        )?;
        visible += 1;
        require!(Instant::now() < deadline, "the retired session did not end")?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The backend waiting for the fixture's own advisory key, other than the
/// excluded ones: `pg_locks` names the key, so other suites cannot match.
async fn waiting_backend(observer: &mut PgConnection, key: i64, excluded: &[i32]) -> Result<i32> {
    let deadline = Instant::now() + OBSERVE;
    loop {
        let pid: Option<i32> = bounded(
            sqlx::query_scalar(
                "SELECT pid FROM pg_catalog.pg_locks \
                 WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1 \
                 AND database = (SELECT oid FROM pg_catalog.pg_database \
                                 WHERE datname = pg_catalog.current_database()) \
                 AND classid::bigint = (($1::bigint >> 32) & 4294967295) \
                 AND objid::bigint = ($1::bigint & 4294967295) \
                 AND pid <> ALL($2)",
            )
            .bind(key)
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
pub(super) fn profiled(fixture: &Fixture) -> Result<(CleanupStack, PgProfiledPool)> {
    profiled_with(fixture, "public", PgSessionTimeouts::disabled(), None)
}

/// A profiled pool whose search path names only `schema`.
pub(super) fn profiled_on(
    fixture: &Fixture,
    schema: &str,
) -> Result<(CleanupStack, PgProfiledPool)> {
    profiled_with(fixture, schema, PgSessionTimeouts::disabled(), None)
}

fn profiled_with(
    fixture: &Fixture,
    schema: &str,
    timeouts: PgSessionTimeouts,
    setting: Option<(&str, &str)>,
) -> Result<(CleanupStack, PgProfiledPool)> {
    let options = (*fixture.pool.connect_options()).clone();
    profiled_from(options, schema, timeouts, setting)
}

/// A profiled pool on the `public` path whose sessions never check for a
/// closed client while a statement runs, whatever the login sets
/// `client_connection_check_interval` to by default. A retired waiter therefore
/// keeps waiting on the server after its socket closes.
pub(super) fn profiled_keeping_waiters(
    fixture: &Fixture,
) -> Result<(CleanupStack, PgProfiledPool)> {
    let options = (*fixture.pool.connect_options())
        .clone()
        .options([("client_connection_check_interval", "0")]);
    profiled_from(options, "public", PgSessionTimeouts::disabled(), None)
}

fn profiled_from(
    options: PgConnectOptions,
    schema: &str,
    timeouts: PgSessionTimeouts,
    setting: Option<(&str, &str)>,
) -> Result<(CleanupStack, PgProfiledPool)> {
    let login = options.get_username().to_owned();
    let mut profile = PgSessionProfile::new(&login, &login, vec![schema.into()], timeouts)?;
    if let Some((name, value)) = setting {
        profile = profile.with_setting(name, value)?;
    }
    let mut cleanup = CleanupStack::new();
    let database = pool_in(
        cleanup.reserve("decision.pool")?,
        PgPoolOptions::new().max_connections(1),
        options,
        profile,
    )?;
    Ok((cleanup, database))
}

/// Await the pool's registered closure; callers run it whether or not their
/// body succeeded.
pub(super) async fn close(cleanup: CleanupStack) -> Result {
    let second = Duration::from_secs(1);
    let budget = CleanupBudget::new(second, second, second)?;
    let report = cleanup.close(budget).await;
    // An unsuccessful report is the error itself, so every hook outcome survives.
    if report.is_success() {
        Ok(())
    } else {
        Err(Box::new(report))
    }
}

/// The statements SQLx logs while acquiring a new connection from `pool`; the
/// connection is detached afterwards, so no release hook runs.
async fn acquisition(pool: &PgPool) -> Result<Vec<String>> {
    let (connection, executed) = statements(bounded(pool.acquire())).await;
    drop(connection??.detach());
    Ok(executed)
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

pub(super) fn code(error: &PgDecisionError) -> Option<String> {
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
    decision_case(
        |fixture, _| profiled(fixture),
        async |_, fixture, database| {
            let pool = database.pool();
            let owner = OperationOwner::new(Duration::from_secs(30))?;
            let read =
                || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.live");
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
            let failed = failed.err().ok_or("a failing decision returned a result")?;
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
                .err()
                .ok_or("two commands returned a result")?;
            require!(
                code(&two).as_deref() == Some("42601"),
                "one command per statement"
            )?;
            let cancelled = OperationOwner::new(BUDGET)?;
            let retained =
                PgDecisionRead::within(database, cancelled.context(), BUDGET, "decision.retain")?
                    .fetch_one(sqlx::query(PID).try_map(|row: PgRow| {
                        cancelled.cancel();
                        row.try_get::<i32, _>(0)
                    }))
                    .await?;
            require!(
                cancelled.context().check() == Err(Interruption::Cancelled),
                "the result was observed in the cancelling poll"
            )?;
            last_statement_then_gone(&mut fixture.observer, retained, PID).await?;
            fixture.retired.extend([first, pooled, retained]);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_runs_under_the_verified_profile_and_retires() -> Result {
    // Distinct timeouts and a custom setting, to observe inside the statement.
    let profile = |fixture: &Fixture, _: &str| {
        let seconds = Duration::from_secs;
        let timeouts = PgSessionTimeouts::new(seconds(7), seconds(3), seconds(11), seconds(13))?;
        profiled_with(
            fixture,
            "public",
            timeouts,
            Some(("app.decision", "profiled")),
        )
    };
    decision_case(profile, async |_, fixture, database| {
        let login = fixture.pool.connect_options().get_username().to_owned();
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        // Control: what acquiring a new profiled connection alone executes.
        let acquired = acquisition(database.pool()).await?;
        let observe = "SELECT pg_backend_pid(), current_user::text, current_schema()::text, \
            current_setting('statement_timeout'), current_setting('app.decision')";
        let read = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.profile")?;
        let (observed, executed) =
            statements(read.fetch_one(sqlx::query(observe).try_map(|row: PgRow| {
                let text = |index: usize| row.try_get::<String, _>(index);
                let settings = [text(1)?, text(2)?, text(3)?, text(4)?];
                Ok((row.try_get::<i32, _>(0)?, settings))
            })))
            .await;
        let (pid, settings) = observed?;
        require!(
            settings == [login.as_str(), "public", "7s", "profiled"],
            "the statement ran under the verified profile"
        )?;
        require!(
            matches!(executed.split_last(), Some((last, before))
                if last == observe && before == acquired.as_slice()),
            "only acquisition precedes the decision; nothing follows it"
        )?;
        require!(
            database.pool().size() == 0,
            "the profiled connection retired"
        )?;
        last_statement_then_gone(&mut fixture.observer, pid, observe).await?;
        let read = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.profile")?;
        let next = read.fetch_one(sqlx::query_scalar::<_, i32>(PID)).await?;
        require!(
            next != pid,
            "every decision read uses a new profiled session"
        )?;
        fixture.retired.extend([pid, next]);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_interruptions_report_their_stage_and_retire() -> Result {
    // Its retired waiters must outlive their closed sockets on the server.
    let profile = |fixture: &Fixture, _: &str| profiled_keeping_waiters(fixture);
    decision_case(profile, async |_, fixture, database| {
        let pool = database.pool();
        let mut held = bounded(pool.acquire()).await??;
        let owner = OperationOwner::new(Duration::from_secs(10))?;
        let mut waiting = Box::pin(
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.acquire")?
                .fetch_one(sqlx::query_scalar::<_, i32>(PID)),
        );
        require!(futures_util::poll!(&mut waiting).is_pending(), "acquisition waits")?;
        owner.cancel();
        let error = waiting
            .await
            .err()
            .ok_or("an interrupted acquisition returned a result")?;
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
                PgDecisionRead::within(database, owner.context(), budget, "decision.blocked")?
                    .execute(sqlx::query(LOCK).bind(fixture.key)),
            );
            let pid = tokio::select! {
                _ = &mut blocked => None,
                pid = waiting_backend(&mut fixture.observer, fixture.key, &fixture.retired) => Some(pid?),
            };
            let pid = pid.ok_or("the decision did not block on the lock")?;
            if reason == Interruption::Cancelled {
                owner.cancel();
            }
            let error = blocked
                .await
                .err()
                .ok_or("an interrupted statement returned a result")?;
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
        bounded(pool.close()).await?;
        for pid in fixture.retired.clone() {
            fixture.blocked(pid).await?;
        }
        Ok(())
    })
    .await
}
