//! Decision reads that create server objects: what committed, what never ran,
//! statements whose result types a new connection does not know yet, and a
//! statement prepared elsewhere. Each case records the objects it created in a
//! `Created` ledger, so teardown drops exactly those on every path.
use super::{
    decision_read::{close, code, profiled},
    fixture,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionError, PgDecisionRead};
use sqlx::{AssertSqlSafe, Executor, PgConnection, Row, SqlSafeStr, Statement, postgres::PgRow};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);
const PID: &str = "SELECT pg_backend_pid()";

async fn run(observer: &mut PgConnection, sql: String) -> Result {
    bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(observer))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into))
}

/// The server objects a test created, as the DROPs that remove them. A DROP is
/// recorded only after its CREATE succeeded, so teardown never removes an
/// object the test did not create; drops run in reverse order.
#[derive(Default)]
struct Created {
    drops: Vec<String>,
}

impl Created {
    async fn create(
        &mut self,
        observer: &mut PgConnection,
        create: String,
        drop: String,
    ) -> Result {
        run(observer, create).await?;
        self.drops.push(drop);
        Ok(())
    }

    async fn remove(self, observer: &mut PgConnection) -> Result {
        let mut outcome = Ok(());
        for drop in self.drops.into_iter().rev() {
            outcome = combine(outcome, run(observer, drop).await);
        }
        outcome
    }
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
    let mut created = Created::default();
    let body = async {
        let create =
            format!("CREATE TABLE {table}(marker text PRIMARY KEY, backend integer NOT NULL)");
        created
            .create(&mut fixture.observer, create, format!("DROP TABLE {table}"))
            .await?;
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
    let dropped = created.remove(&mut fixture.observer).await;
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
    let mut created = Created::default();
    let body = async {
        let create = format!("CREATE TABLE {table}(marker text PRIMARY KEY)");
        created
            .create(&mut fixture.observer, create, format!("DROP TABLE {table}"))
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
    let dropped = created.remove(&mut fixture.observer).await;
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
        let missing = read()?
            .fetch_one(sqlx::query_scalar::<_, i32>(empty))
            .await
            .err()
            .ok_or("fetch_one returned a row from a command without rows")?;
        require!(
            matches!(&missing, PgDecisionError::Statement(failure)
                if matches!(failure.native(), sqlx::Error::RowNotFound)),
            "fetch_one on a completed command without rows is RowNotFound, not NoCommand"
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
    let mut created = Created::default();
    let body = async {
        let create = format!("CREATE TYPE {kind} AS ENUM ('ready')");
        created
            .create(&mut fixture.observer, create, format!("DROP TYPE {kind}"))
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
    let dropped = created.remove(&mut fixture.observer).await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_describes_a_statement_prepared_elsewhere_on_its_own_connection() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!("batter_decision_other_{}", fixture.key);
    let name = format!("batter_decision_flags_{}", fixture.key);
    let (cleanup, database) = match profiled(&fixture) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let mut created = Created::default();
    let body = async {
        // Two relations with one name and their columns in opposite orders. The
        // profile's search path finds public's; the other schema's has the
        // opposite values.
        let public = format!("public.{name}");
        let create = format!("CREATE TABLE {public}(approved boolean, blocked boolean)");
        created
            .create(
                &mut fixture.observer,
                create,
                format!("DROP TABLE {public}"),
            )
            .await?;
        let create = format!("CREATE SCHEMA {schema}");
        created
            .create(
                &mut fixture.observer,
                create,
                format!("DROP SCHEMA {schema} CASCADE"),
            )
            .await?;
        let other = format!("{schema}.{name}");
        run(
            &mut fixture.observer,
            format!(
                "INSERT INTO {public} VALUES (true, false); \
                 CREATE TABLE {other}(blocked boolean, approved boolean); \
                 INSERT INTO {other} VALUES (true, false)"
            ),
        )
        .await?;
        // Prepare on a connection whose search path finds the other relation.
        let mut elsewhere = bounded(fixture.pool.acquire()).await??.detach();
        let path = format!("SET search_path TO {schema}");
        bounded(sqlx::raw_sql(AssertSqlSafe(path)).execute(&mut elsewhere)).await??;
        let select = format!("SELECT * FROM {name}");
        let statement = bounded(elsewhere.prepare(AssertSqlSafe(select).into_sql_str())).await??;
        drop(elsewhere);
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let approved =
            PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.prepared")?
                .fetch_one(
                    statement
                        .query()
                        .map(|row: PgRow| row.get::<bool, _>("approved")),
                )
                .await?;
        require!(
            approved,
            "the decision connection's own column order decides, not the foreign statement's"
        )?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    }
    .await;
    let closed = close(cleanup).await;
    let dropped = created.remove(&mut fixture.observer).await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_never_drop_an_object_they_did_not_create() -> Result {
    let mut fixture = fixture().await?;
    let table = format!("public.batter_decision_existing_{}", fixture.key);
    // An object this case creates outside any ledger, with a row in it.
    let create = format!("CREATE TABLE {table}(marker text)");
    if let Err(error) = run(&mut fixture.observer, create.clone()).await {
        return fixture.finish(Err(error)).await;
    }
    let body = async {
        run(
            &mut fixture.observer,
            format!("INSERT INTO {table} VALUES ('kept')"),
        )
        .await?;
        let mut created = Created::default();
        let collided = created
            .create(&mut fixture.observer, create, format!("DROP TABLE {table}"))
            .await;
        require!(collided.is_err(), "a colliding CREATE fails")?;
        created.remove(&mut fixture.observer).await?;
        let count = format!("SELECT count(*) FROM {table} WHERE marker = 'kept'");
        let kept: i64 =
            bounded(sqlx::query_scalar(AssertSqlSafe(count)).fetch_one(&mut fixture.observer))
                .await??;
        require!(kept == 1, "the existing object and its row survive")?;
        Ok(())
    }
    .await;
    let dropped = run(&mut fixture.observer, format!("DROP TABLE {table}")).await;
    fixture.finish(combine(body, dropped)).await
}
