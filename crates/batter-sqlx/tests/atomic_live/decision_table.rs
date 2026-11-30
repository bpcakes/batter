//! Decision reads that create server objects: what committed, what never ran,
//! and statements whose result types a new connection does not know yet. Every
//! case creates its objects inside the body, so teardown drops them on every
//! path.
use super::{
    decision_read::{close, code, profiled},
    fixture,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionError, PgDecisionRead};
use sqlx::{AssertSqlSafe, PgConnection, Row, postgres::PgRow};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);
const PID: &str = "SELECT pg_backend_pid()";

async fn run(observer: &mut PgConnection, sql: String) -> Result {
    bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(observer))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into))
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_after_an_abandoned_raw_transaction_commits_and_sees_no_stale_rows() -> Result
{
    let mut fixture = fixture().await?;
    let table = format!("public.batter_decision_{}", fixture.key);
    let (cleanup, database) = match profiled(&fixture) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let body = async {
        let create =
            format!("CREATE TABLE {table}(marker text PRIMARY KEY, backend integer NOT NULL)");
        run(&mut fixture.observer, create).await?;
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
        Ok(())
    }
    .await;
    let closed = close(cleanup).await;
    let dropped = run(
        &mut fixture.observer,
        format!("DROP TABLE IF EXISTS {table}"),
    )
    .await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_refuses_two_commands_and_runs_neither() -> Result {
    let mut fixture = fixture().await?;
    let table = format!("public.batter_decision_two_{}", fixture.key);
    let (cleanup, database) = match profiled(&fixture) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let body = async {
        run(
            &mut fixture.observer,
            format!("CREATE TABLE {table}(marker text PRIMARY KEY)"),
        )
        .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.two");
        let two =
            format!("INSERT INTO {table} VALUES ('first'); INSERT INTO {table} VALUES ('second')");
        let text = || AssertSqlSafe(two.clone());
        // Any caller can drain a sealed value through SQLx's public `Execute`.
        let mut plain = sqlx::query(text());
        let mut mapped = sqlx::query(text()).map(|row: PgRow| row.get::<i64, _>(0));
        let mut scalar = sqlx::query_scalar::<_, i64>(text());
        sqlx::Execute::take_arguments(&mut plain)?;
        sqlx::Execute::take_arguments(&mut mapped)?;
        sqlx::Execute::take_arguments(&mut scalar)?;
        let refused = [
            read()?.execute(plain).await.map(|_| ()),
            read()?.fetch_optional(mapped).await.map(|_| ()),
            read()?.fetch_optional(scalar).await.map(|_| ()),
        ];
        require!(
            refused
                .iter()
                .all(|outcome| matches!(outcome, Err(PgDecisionError::ArgumentsTaken))),
            "a value without bind arguments is refused"
        )?;
        // With its arguments, the same text is one prepared statement, which
        // PostgreSQL refuses before running either command.
        let prepared = read()?
            .execute(sqlx::query(text()))
            .await
            .err()
            .ok_or("two commands returned a result")?;
        require!(
            code(&prepared).as_deref() == Some("42601"),
            "one command per prepared statement"
        )?;
        let count = format!("SELECT count(*) FROM {table}");
        let rows: i64 =
            bounded(sqlx::query_scalar(AssertSqlSafe(count)).fetch_one(&mut fixture.observer))
                .await??;
        require!(rows == 0, "neither command ran")?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    }
    .await;
    let closed = close(cleanup).await;
    let dropped = run(
        &mut fixture.observer,
        format!("DROP TABLE IF EXISTS {table}"),
    )
    .await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_reports_a_text_without_a_command() -> Result {
    let fixture = fixture().await?;
    let (cleanup, database) = match profiled(&fixture) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let body = async {
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.empty");
        // PostgreSQL answers these with EmptyQueryResponse: no command ran.
        for text in ["", "-- no command", ";"] {
            let outcomes = [
                read()?.execute(sqlx::query(text)).await.map(|_| ()),
                read()?
                    .fetch_optional(sqlx::query_scalar::<_, i32>(text))
                    .await
                    .map(|_| ()),
                read()?.fetch_all(sqlx::query(text)).await.map(|_| ()),
                read()?
                    .fetch_one(sqlx::query_scalar::<_, i32>(text))
                    .await
                    .map(|_| ()),
            ];
            require!(
                outcomes
                    .iter()
                    .all(|outcome| matches!(outcome, Err(PgDecisionError::NoCommand))),
                "a text without a command is no decision"
            )?;
        }
        // A command that completes without rows is still a decision.
        let empty = "SELECT 1 WHERE false";
        let none = read()?
            .fetch_optional(sqlx::query_scalar::<_, i32>(empty))
            .await?;
        require!(none.is_none(), "a completed command without rows")?;
        let result = read()?.execute(sqlx::query(empty)).await?;
        require!(
            result.rows_affected() == 0,
            "a completed command affecting none"
        )?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    }
    .await;
    let closed = close(cleanup).await;
    fixture.finish(combine(body, closed)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_runs_custom_result_types_on_new_connections() -> Result {
    let mut fixture = fixture().await?;
    let kind = format!("public.batter_decision_kind_{}", fixture.key);
    let (cleanup, database) = match profiled(&fixture) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let body = async {
        run(
            &mut fixture.observer,
            format!("CREATE TYPE {kind} AS ENUM ('ready')"),
        )
        .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.kind");
        let select = format!("SELECT 'ready'::{kind} AS state");
        // Each read opens a new connection, whose SQLx type cache does not know
        // the enum: SQLx looks it up between Parse and Bind with simple queries,
        // which would destroy an unnamed statement.
        let unnamed = sqlx::query(AssertSqlSafe(select.clone())).persistent(false);
        let row = read()?.fetch_one(unnamed).await?;
        let state: String = row.try_get_unchecked(0)?;
        require!(state == "ready", "a persistent(false) value still runs")?;
        let mapped = sqlx::query(AssertSqlSafe(select)).map(|_: PgRow| ());
        let result = read()?.execute(mapped).await?;
        require!(result.rows_affected() == 1, "execute(Map) still runs")?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    }
    .await;
    let closed = close(cleanup).await;
    let dropped = run(&mut fixture.observer, format!("DROP TYPE IF EXISTS {kind}")).await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}
