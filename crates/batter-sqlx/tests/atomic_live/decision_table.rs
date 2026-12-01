//! Decision reads that create server objects: what committed, what never ran,
//! statements whose result types a new connection does not know yet, and a
//! statement prepared elsewhere. Each case owns only the objects it proves it
//! created (see `decision_objects`), and every observation inside a body is
//! fallible, so teardown runs and drops exactly those objects on every path.
use super::{
    decision_objects::{Created, Kind, Object, run},
    decision_read::{close, code, profiled},
    fixture,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionError, PgDecisionRead};
use sqlx::{AssertSqlSafe, Executor, Row, SqlSafeStr, Statement, postgres::PgRow};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);
const PID: &str = "SELECT pg_backend_pid()";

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
        let object = Object::new(Kind::Table, &table);
        let columns = "(marker text PRIMARY KEY, backend integer NOT NULL)";
        created
            .create(&mut fixture.observer, object, columns)
            .await?;
        // Through the native escape hatch, leave a raw transaction holding an
        // uncommitted write on the pool's only session, then return it.
        let mut abandoned = bounded(database.pool().acquire()).await??;
        let write = format!("BEGIN; INSERT INTO {table} VALUES ('stale', pg_backend_pid())");
        let setup: Result<i32> = async {
            let stale = bounded(sqlx::query_scalar(PID).fetch_one(&mut *abandoned)).await??;
            bounded(sqlx::raw_sql(AssertSqlSafe(write)).execute(&mut *abandoned)).await??;
            Ok(stale)
        }
        .await;
        let stale = match setup {
            // The case exercises this return: the release hook must roll the
            // raw transaction back.
            Ok(stale) => {
                drop(abandoned);
                stale
            }
            // A session left in an unknown state never returns to the pool.
            Err(error) => {
                drop(abandoned.detach());
                return Err(error);
            }
        };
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
        let object = Object::new(Kind::Table, &table);
        created
            .create(&mut fixture.observer, object, "(marker text PRIMARY KEY)")
            .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.two");
        let two =
            format!("INSERT INTO {table} VALUES ('first'); INSERT INTO {table} VALUES ('second')");
        let text = || AssertSqlSafe(two.clone());
        // Any caller can drain a sealed value through SQLx's public `Execute`.
        let mut plain = sqlx::query(text());
        let mut mapped = sqlx::query(text()).try_map(|row: PgRow| row.try_get::<i64, _>(0));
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
        let object = Object::new(Kind::Type, &kind);
        created
            .create(&mut fixture.observer, object, "AS ENUM ('ready')")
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
        let mapped = sqlx::query(AssertSqlSafe(select)).try_map(|_: PgRow| Ok(()));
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
        let object = Object::new(Kind::Table, &public);
        let columns = "(approved boolean, blocked boolean)";
        created.create(&mut fixture.observer, object, columns).await?;
        let object = Object::new(Kind::Schema, &schema);
        created.create(&mut fixture.observer, object, "").await?;
        let other = format!("{schema}.{name}");
        let object = Object::new(Kind::Table, &other);
        let columns = "(blocked boolean, approved boolean)";
        created.create(&mut fixture.observer, object, columns).await?;
        run(
            &mut fixture.observer,
            format!("INSERT INTO {public} VALUES (true, false); INSERT INTO {other} VALUES (true, false)"),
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
                        .try_map(|row: PgRow| row.try_get::<bool, _>("approved")),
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
#[expect(
    clippy::too_many_lines,
    reason = "one live scenario keeps its steps in execution order"
)]
async fn decision_fixtures_never_drop_an_object_they_did_not_create() -> Result {
    let mut fixture = fixture().await?;
    let name = |label: &str| format!("public.batter_decision_{label}_{}", fixture.key);
    let (existing, view) = (name("existing"), name("dependent"));
    let (failed, aborted) = (name("failed"), name("aborted"));
    let (late, later) = (name("late"), name("later"));
    let (moved, renamed) = (name("moved"), name("renamed"));
    let (guarded, attached) = (name("guarded"), name("attached"));
    let schema = format!("batter_decision_owned_{}", fixture.key);
    let inner = format!("{schema}.batter_decision_inner");
    // `direct` owns what this case creates for itself; `created` is under test.
    let mut direct = Created::default();
    let mut created = Created::default();
    let body = async {
        let object = Object::new(Kind::Table, &existing);
        direct
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        run(
            &mut fixture.observer,
            format!("INSERT INTO {existing} VALUES ('kept')"),
        )
        .await?;
        // The existing table carries another nonce, so a colliding CREATE never owns it.
        let object = Object::new(Kind::Table, &existing);
        let collided = created
            .create(&mut fixture.observer, object, "(marker text)")
            .await;
        require!(
            collided.is_err() && created.is_empty(),
            "a colliding object is not owned"
        )?;
        // Rolled back after the local bound: the proof waits for that error,
        // which is not its own, and owns nothing.
        let object = Object::new(Kind::Table, &failed);
        let failing = "(marker text); SELECT pg_sleep(2.5); SELECT 1 / 0";
        let rolled_back = created.create(&mut fixture.observer, object, failing).await;
        require!(
            rolled_back.is_err() && created.is_empty(),
            "a CREATE rolled back after the bound is not owned"
        )?;
        // Still running after the proof's bound too, then rolled back: it stays
        // recorded, and its late error is not the next statement's.
        let object = Object::new(Kind::Table, &aborted);
        let aborting = "(marker text); SELECT pg_sleep(5); SELECT 1 / 0";
        let unobserved = created
            .create(&mut fixture.observer, object, aborting)
            .await;
        require!(
            unobserved.is_err() && created.unresolved(&aborted),
            "an attempt whose outcome was not observed stays recorded"
        )?;
        // Acknowledged after the local bound: its nonce proves it ours.
        let object = Object::new(Kind::Table, &late);
        let slow = "(marker text); SELECT pg_sleep(2.5)";
        let acknowledged_late = created.create(&mut fixture.observer, object, slow).await;
        require!(
            acknowledged_late.is_err() && created.owns(&late),
            "a CREATE acknowledged after the bound is owned"
        )?;
        // Acknowledged after the proof's bound too: unresolved until teardown.
        let object = Object::new(Kind::Table, &later);
        let slower = "(marker text); SELECT pg_sleep(5)";
        let unproven = created.create(&mut fixture.observer, object, slower).await;
        require!(
            unproven.is_err() && created.unresolved(&later),
            "a CREATE acknowledged after both bounds stays recorded"
        )?;
        // Owned, then renamed away with a replacement under its name: teardown
        // finds the original by its nonce and never touches the replacement.
        let object = Object::new(Kind::Table, &moved);
        created
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        let away = format!("ALTER TABLE {moved} RENAME TO batter_decision_renamed_{}", fixture.key);
        run(&mut fixture.observer, away).await?;
        let object = Object::new(Kind::Table, &moved);
        direct
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        run(
            &mut fixture.observer,
            format!("INSERT INTO {moved} VALUES ('replacement')"),
        )
        .await?;
        // A sequence created separately and OWNED BY an owned table would be
        // dropped with the table even under RESTRICT, so its removal refuses.
        let object = Object::new(Kind::Table, &guarded);
        created
            .create(&mut fixture.observer, object, "(marker integer)")
            .await?;
        let object = Object::new(Kind::Sequence, &attached);
        let owned_by = format!("OWNED BY {guarded}.marker");
        direct
            .create(&mut fixture.observer, object, &owned_by)
            .await?;
        let object = Object::new(Kind::Schema, &schema);
        created.create(&mut fixture.observer, object, "").await?;
        let object = Object::new(Kind::Table, &inner);
        created
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        let object = Object::new(Kind::View, &view);
        let dependent = format!("AS SELECT marker FROM {inner}");
        direct
            .create(&mut fixture.observer, object, &dependent)
            .await?;
        // Teardown removes only the objects carrying the attempts' nonces: it
        // drops the late tables and the renamed original, forgets the
        // rolled-back attempt, and RESTRICT refuses to drop what an object the
        // fixture does not own depends on.
        let refused = created.remove(&mut fixture.observer).await;
        let settled = [&aborted, &late, &later, &moved]
            .into_iter()
            .all(|table| !created.owns(table) && !created.unresolved(table));
        require!(
            refused.is_err()
                && created.owns(&schema)
                && created.owns(&inner)
                && created.owns(&guarded)
                && settled,
            "teardown drops proven objects, forgets the others and keeps what it may not drop"
        )?;
        let survivors = format!(
            "SELECT (SELECT count(*) FROM {existing} WHERE marker = 'kept') \
             + (SELECT count(*) FROM {moved} WHERE marker = 'replacement') \
             + (to_regclass($1) IS NOT NULL)::int + (to_regclass($2) IS NOT NULL)::int"
        );
        let kept: i64 = bounded(
            sqlx::query_scalar(AssertSqlSafe(survivors))
                .bind(&view)
                .bind(&attached)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            kept == 4,
            "the existing row, the replacement's row, the dependent view and the attached sequence survive"
        )?;
        let absent = "SELECT num_nulls(to_regclass($1), to_regclass($2), to_regclass($3), \
                      to_regclass($4), to_regclass($5)) = 5";
        let gone: bool = bounded(
            sqlx::query_scalar(absent)
                .bind(&failed)
                .bind(&aborted)
                .bind(&late)
                .bind(&later)
                .bind(&renamed)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            gone,
            "the late tables and the renamed original were dropped; the rolled-back ones never committed"
        )?;
        Ok(())
    }
    .await;
    // This case's own objects first (the view holds the dependency), then the fixture's.
    let direct_removed = direct.remove(&mut fixture.observer).await;
    let removed = created.remove(&mut fixture.observer).await;
    fixture
        .finish(combine(combine(body, direct_removed), removed))
        .await
}
