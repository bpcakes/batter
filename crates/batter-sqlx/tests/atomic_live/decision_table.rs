//! Decision reads that create server objects: what committed, what never ran,
//! statements whose result types a new connection does not know yet, statements
//! previously prepared against another column order, named/scalar column checks,
//! and texts without a command. Each case runs through `decision_case`, which
//! gives it a schema of its own and tears that schema down after the body.
use super::{
    decision_backend::{Backend, IDENTITY},
    decision_read::{code, profiled, profiled_on},
    decision_schema::decision_case,
    support::{Result, bounded, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionError, PgDecisionQuery, PgDecisionRead, try_get_unique};
use sqlx::{AssertSqlSafe, Connection, Executor, Row, SqlSafeStr, postgres::PgRow};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);

async fn wait_for_row_conflict(writer: &mut sqlx::PgConnection) -> Result {
    const WAITING: &str = "SELECT EXISTS (SELECT FROM pg_catalog.pg_locks WHERE NOT granted \
         AND locktype = 'transactionid' AND transactionid = pg_catalog.pg_current_xact_id()::xid)";
    bounded(async {
        while !sqlx::query_scalar::<_, bool>(WAITING)
            .fetch_one(&mut *writer)
            .await?
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_rechecks_target_rows_at_read_committed() -> Result {
    const REVISIONS: &str = "SELECT revision FROM revisions ORDER BY id";
    const LOCK: &str = "SELECT ARRAY[t.revision, (SELECT revision FROM revisions WHERE id = 2)] \
                        FROM revisions t WHERE t.id = 1 FOR UPDATE OF t";
    const UPDATE: &str = "UPDATE revisions t SET revision = -1 WHERE t.id = 1 \
                          AND t.revision = (SELECT revision FROM revisions WHERE id = 2) \
                          RETURNING ARRAY[t.revision]";
    decision_case(profiled_on, async |schema, fixture, database| {
        let table = schema.object("revisions");
        schema
            .run(format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, revision int NOT NULL); \
                 INSERT INTO {table} VALUES (1, 0), (2, 0)"
            ))
            .await?;
        let mut writer = bounded(fixture.pool.acquire()).await??.detach();
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read =
            || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.visibility");
        for (old, sql, expected) in [(0, LOCK, Some(vec![1, 0])), (1, UPDATE, None)] {
            let mut tx = bounded(writer.begin()).await??;
            let advance = format!("UPDATE {table} SET revision = revision + 1");
            bounded(sqlx::query(AssertSqlSafe(advance)).execute(&mut *tx)).await??;
            let before = read()?
                .fetch_all(PgDecisionQuery::scalar::<i32>(REVISIONS))
                .await?;
            require!(
                before == [old, old],
                "the nonlocking read saw the committed pair"
            )?;

            let query = PgDecisionQuery::scalar::<Vec<i32>>(sql);
            let mut decision = std::pin::pin!(read()?.fetch_optional(query));
            tokio::select! {
                early = &mut decision => {
                    early?;
                    return Err("decision completed before waiting for its target row".into());
                }
                waiting = wait_for_row_conflict(&mut tx) => waiting?,
            }
            bounded(tx.commit()).await??;
            let result = decision.await?;
            require!(
                result == expected,
                "the target was rechecked with the other row at its old revision"
            )?;
            let after = read()?
                .fetch_all(PgDecisionQuery::scalar::<i32>(REVISIONS))
                .await?;
            require!(
                after == [old + 1, old + 1],
                "the writer committed both revisions together"
            )?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_after_an_abandoned_raw_transaction_commits_and_sees_no_stale_rows() -> Result
{
    decision_case(profiled_on, async |schema, fixture, database| {
        let table = schema.object("decided");
        let columns =
            "(marker text PRIMARY KEY, backend integer NOT NULL, started bigint NOT NULL)";
        schema
            .run(format!("CREATE TABLE {table} {columns}"))
            .await?;
        let mut abandoned = bounded(database.pool().acquire()).await??;
        let write =
            format!("BEGIN; INSERT INTO {table} SELECT 'stale', own.* FROM ({IDENTITY}) AS own");
        let setup: Result<Backend> = async {
            let stale = bounded(sqlx::query_as(IDENTITY).fetch_one(&mut *abandoned)).await??;
            bounded(sqlx::raw_sql(AssertSqlSafe(write)).execute(&mut *abandoned)).await??;
            Ok(stale)
        }
        .await;
        let stale = match setup {
            Ok(stale) => {
                drop(abandoned);
                stale
            }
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
            "INSERT INTO {table} SELECT 'decided', own.* FROM ({IDENTITY}) AS own \
             WHERE NOT EXISTS (SELECT 1 FROM {table} WHERE marker = 'stale')"
        );
        let decided = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.reset")?
            .execute(PgDecisionQuery::new(AssertSqlSafe(decide)))
            .await?;
        require!(
            decided.rows_affected() == 1,
            "the decision saw no stale row"
        )?;
        require!(
            database.pool().size() == 0,
            "the decision retired its session"
        )?;
        let read = format!("SELECT marker, backend, started FROM {table} ORDER BY marker");
        let rows: Vec<(String, i32, i64)> =
            bounded(sqlx::query_as(AssertSqlSafe(read)).fetch_all(&mut fixture.observer)).await??;
        require!(
            rows == [("decided".to_owned(), stale.pid, stale.started)],
            "the decision committed on the reset session; the stale write never did"
        )?;
        fixture.retired.push(stale);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_refuses_two_commands_and_runs_neither() -> Result {
    decision_case(profiled_on, async |schema, fixture, database| {
        let table = schema.object("pair");
        schema
            .run(format!("CREATE TABLE {table} (marker text PRIMARY KEY)"))
            .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.two");
        let two =
            format!("INSERT INTO {table} VALUES ('first'); INSERT INTO {table} VALUES ('second')");
        let text = || AssertSqlSafe(two.clone());
        let outcomes = [
            read()?
                .execute(PgDecisionQuery::new(text()))
                .await
                .map(|_| ()),
            read()?
                .fetch_optional(
                    PgDecisionQuery::new(text()).try_map(|row: PgRow| row.try_get::<i64, _>(0)),
                )
                .await
                .map(|_| ()),
            read()?
                .fetch_one(PgDecisionQuery::scalar::<i64>(text()))
                .await
                .map(|_| ()),
            read()?
                .fetch_all(PgDecisionQuery::scalar::<i64>(text()))
                .await
                .map(|_| ()),
        ];
        require!(
            outcomes
                .iter()
                .all(|outcome| outcome.as_ref().err().and_then(code).as_deref() == Some("42601")),
            "PostgreSQL refuses multi-command prepared statements before executing either command"
        )?;
        let count = format!("SELECT count(*) FROM {table}");
        let rows: i64 =
            bounded(sqlx::query_scalar(AssertSqlSafe(count)).fetch_one(&mut fixture.observer))
                .await??;
        require!(rows == 0, "neither command ran")?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_reports_a_text_without_a_command() -> Result {
    decision_case(
        |fixture, _| profiled(fixture),
        async |_, _, database| {
            let owner = OperationOwner::new(Duration::from_secs(30))?;
            let read =
                || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.empty");
            for text in ["", "-- no command", ";"] {
                let outcomes = [
                    read()?
                        .execute(PgDecisionQuery::new(text))
                        .await
                        .map(|_| ()),
                    read()?
                        .fetch_optional(PgDecisionQuery::scalar::<i32>(text))
                        .await
                        .map(|_| ()),
                    read()?
                        .fetch_all(PgDecisionQuery::new(text))
                        .await
                        .map(|_| ()),
                    read()?
                        .fetch_one(PgDecisionQuery::scalar::<i32>(text))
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
            let empty = "SELECT 1 WHERE false";
            let none = read()?
                .fetch_optional(PgDecisionQuery::scalar::<i32>(empty))
                .await?;
            require!(none.is_none(), "a completed command without rows")?;
            let result = read()?.execute(PgDecisionQuery::new(empty)).await?;
            require!(
                result.rows_affected() == 0,
                "a completed command affecting none"
            )?;
            let missing = read()?
                .fetch_one(PgDecisionQuery::scalar::<i32>(empty))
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
        },
    )
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_runs_custom_result_types_on_new_connections() -> Result {
    decision_case(profiled_on, async |schema, _, database| {
        let kind = schema.object("kind");
        schema
            .run(format!("CREATE TYPE {kind} AS ENUM ('ready')"))
            .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.kind");
        let select = format!("SELECT 'ready'::{kind} AS state");
        // Each read opens a new connection, whose SQLx type cache does not know
        // the enum: SQLx resolves the result OID between Parse and Bind with
        // simple queries, which would destroy an unnamed statement.
        let row = read()?
            .fetch_one(PgDecisionQuery::new(AssertSqlSafe(select.clone())))
            .await?;
        let state: String = row.try_get_unchecked(0)?;
        require!(state == "ready", "named preparation survives OID lookup")?;
        let result = read()?
            .execute(PgDecisionQuery::new(AssertSqlSafe(select)))
            .await?;
        require!(result.rows_affected() == 1, "execute runs named statement")?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_describes_a_statement_prepared_elsewhere_on_its_own_connection() -> Result {
    decision_case(profiled_on, async |schema, _, database| {
        // Two relations named flags with opposite column orders: the schema's,
        // and a temporary one prepared on an earlier checkout of the same pool.
        let flags = schema.object("flags");
        schema
            .run(format!(
                "CREATE TABLE {flags} (approved boolean, blocked boolean); \
                 INSERT INTO {flags} VALUES (true, false)"
            ))
            .await?;
        let mut earlier = bounded(database.pool().acquire()).await??;
        let path = format!(
            "SET search_path TO pg_temp, {}; \
             CREATE TEMPORARY TABLE flags (blocked boolean, approved boolean); \
             INSERT INTO pg_temp.flags VALUES (false, false)",
            schema.name()
        );
        let prepared: Result<()> = async {
            bounded(sqlx::raw_sql(AssertSqlSafe(path)).execute(&mut *earlier)).await??;
            bounded(earlier.prepare("SELECT * FROM flags".into_sql_str())).await??;
            Ok(())
        }
        .await;
        match prepared {
            Ok(()) => drop(earlier),
            Err(error) => {
                drop(earlier.detach());
                return Err(error);
            }
        }
        bounded(async {
            while database.pool().num_idle() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let approved =
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.prepared")?
                .fetch_one(PgDecisionQuery::column::<bool>(
                    "SELECT * FROM flags",
                    "approved",
                ))
                .await?;
        require!(
            approved,
            "the reset decision connection describes against its own schema"
        )?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn mapped_decision_checks_the_requested_field_type_and_exact_database_label() -> Result {
    struct Decision<T = i32> {
        first: Option<T>,
        second: i64,
    }

    decision_case(profiled_on, async |_, _, database| {
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = |sql: &'static str| {
            let query = PgDecisionQuery::new(sql).try_map(|row| -> sqlx::Result<Decision<i64>> {
                Ok(Decision {
                    first: try_get_unique(&row, "first!: i64")?,
                    second: try_get_unique(&row, "second")?,
                })
            });
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.mapped")
                .map(|decision| decision.fetch_one(query))
        };
        let result = read(r#"SELECT 22::int8 AS second, 11::int8 AS "first!: i64""#)?.await?;
        require!(
            result.first == Some(11) && result.second == 22,
            "map each database label to the requested field"
        )?;
        let drift = read(r#"SELECT 22::int8 AS second, NULL::int4 AS "first!: i64""#)?.await;
        require!(
            matches!(drift, Err(PgDecisionError::Statement(ref failure))
                if matches!(failure.native(), sqlx::Error::ColumnDecode { index, .. } if index == "first!: i64")),
            "reject a NULL with the default generic type when the caller requests i64"
        )
    }).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_requires_one_matching_field_for_a_named_decision() -> Result {
    decision_case(profiled_on, async |_, _, database| {
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let read = |text: &'static str| {
            let query = PgDecisionQuery::new(text)
                .try_map(|row| try_get_unique::<Option<bool>>(&row, "approved"));
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.field")
                .map(|decision| decision.fetch_one(query))
        };
        for text in [
            "SELECT true AS approved, false AS blocked",
            "SELECT false AS blocked, true AS approved",
        ] {
            require!(
                read(text)?.await? == Some(true),
                "distinct names survive reordering"
            )?;
        }
        let ambiguous = read("SELECT true AS approved, false AS approved")?.await;
        require!(
            matches!(ambiguous, Err(PgDecisionError::Statement(ref failure))
                if matches!(failure.native(), sqlx::Error::ColumnDecode { index, .. } if index == "approved")),
            "reject duplicate Boolean names before returning a decision"
        )?;
        let missing = read("SELECT true AS blocked")?.await;
        require!(
            matches!(missing, Err(PgDecisionError::Statement(ref failure))
                if matches!(failure.native(), sqlx::Error::ColumnNotFound(name) if name == "approved")),
            "report the missing decision field"
        )?;
        require!(
            read("SELECT NULL::boolean AS approved")?.await?.is_none(),
            "a nullable Boolean field decodes to None"
        )?;
        for text in [
            "SELECT 1::integer AS approved",
            "SELECT NULL::integer AS approved",
        ] {
            let incompatible = read(text)?.await;
            require!(
                matches!(incompatible, Err(PgDecisionError::Statement(ref failure))
                    if matches!(failure.native(), sqlx::Error::ColumnDecode { index, .. } if index == "approved")),
                "reject an incompatible projection regardless of the field value"
            )?;
        }
        // PgDecisionQuery::scalar also enforces single-column arity and NULL type compatibility.
        for bad_scalar in ["SELECT true, false", "SELECT NULL::integer"] {
            let err = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.scalar")?
                .fetch_one(PgDecisionQuery::scalar::<Option<bool>>(bad_scalar))
                .await;
            require!(
                matches!(err, Err(PgDecisionError::Statement(ref failure))
                    if matches!(failure.native(), sqlx::Error::ColumnDecode { .. })),
                "scalar rejects multi-column and incompatible NULL projections"
            )?;
        }
        Ok(())
    })
    .await
}
