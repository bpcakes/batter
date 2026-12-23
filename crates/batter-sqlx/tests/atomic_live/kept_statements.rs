use super::{
    profiled_atomic::wait_for_idle,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::{OperationContext, OperationError, OperationOwner};
use batter_sqlx::{
    PgAtomicError, PgDecisionError, PgDecisionQuery, PgDecisionRead, PgProfiledPool, PgScopeError,
    PgScopedSql, PgSessionProfile, PgSessionTimeouts,
};
use sqlx::{
    Connection, Executor, PgConnection, SqlSafeStr, Statement,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::time::Duration;

const ORIGIN: &str = "SELECT origin FROM items";
const TENANTS: &str = "SELECT tenant FROM guarded ORDER BY tenant";
type Outcome<T> =
    std::result::Result<T, OperationError<PgAtomicError<T, PgScopeError<sqlx::Error>>>>;

struct Kept {
    admin: PgConnection,
    database: PgProfiledPool,
    context: OperationContext,
    key: String,
    expect_kept: bool,
}

impl Kept {
    async fn new(setting: Option<(&str, &str)>) -> Result<Self> {
        let options: PgConnectOptions = super::support::live_url(
            "BATTER_SQLX_ADMIN_URL",
            "live checks require BATTER_SQLX_ADMIN_URL",
        )?
        .parse()?;
        let mut admin = bounded(PgConnection::connect_with(&options)).await??;
        let (server_num, server_version): (String, String) = sqlx::query_as(
            "SELECT current_setting('server_version_num'), current_setting('server_version')",
        )
        .fetch_one(&mut admin)
        .await?;
        let expect_kept = matches!(
            admin.server_version_num(),
            Some(180_006..=180_099 | 190_001..)
        ) && match server_num.parse::<u32>() {
            Ok(180_006..190_000) => true,
            Ok(n @ 190_001..) if n % 10_000 != 0 => true,
            Ok(n @ 190_000..) if n % 10_000 == 0 => server_version
                .strip_prefix(&format!("{}.0", n / 10_000))
                .is_some_and(|rest| {
                    rest.as_bytes()
                        .first()
                        .is_none_or(|b| !b.is_ascii_alphanumeric())
                }),
            _ => false,
        };
        let key = uuid::Uuid::new_v4().simple().to_string();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE ROLE kept_login_{key} LOGIN PASSWORD 'kept-test-password'; \
             CREATE ROLE kept_{key}; CREATE ROLE kept_all_{key}; \
             GRANT kept_{key} TO kept_login_{key} WITH INHERIT FALSE, SET TRUE; \
             CREATE SCHEMA kept_{key}; CREATE SCHEMA kept_shadow_{key}; \
             GRANT USAGE ON SCHEMA kept_{key}, kept_shadow_{key} TO kept_{key}; \
             CREATE TABLE kept_{key}.items (origin text NOT NULL); \
             INSERT INTO kept_{key}.items VALUES ('trusted'); \
             CREATE TABLE kept_shadow_{key}.items (origin text NOT NULL); \
             INSERT INTO kept_shadow_{key}.items VALUES ('shadow'); \
             CREATE TABLE kept_{key}.flags (approved boolean NOT NULL, blocked boolean NOT NULL); \
             INSERT INTO kept_{key}.flags VALUES (true, false); \
             CREATE TABLE kept_shadow_{key}.flags (blocked boolean NOT NULL, approved boolean NOT NULL); \
             INSERT INTO kept_shadow_{key}.flags VALUES (false, true); \
             CREATE TABLE kept_{key}.guarded (tenant text NOT NULL); \
             INSERT INTO kept_{key}.guarded VALUES ('one'), ('two'); \
             ALTER TABLE kept_{key}.guarded ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY own ON kept_{key}.guarded TO kept_{key} \
                 USING (tenant = current_setting('app.tenant', true)); \
             CREATE POLICY every ON kept_{key}.guarded TO kept_all_{key} USING (true); \
             GRANT SELECT ON ALL TABLES IN SCHEMA kept_{key}, kept_shadow_{key} TO kept_{key}"
        )))
        .execute(&mut admin)
        .await?;
        let mut profile = PgSessionProfile::new(
            format!("kept_login_{key}"),
            format!("kept_{key}"),
            vec![format!("kept_{key}")],
            PgSessionTimeouts::disabled(),
        )?
        .with_kept_prepared_statements();
        if let Some((name, value)) = setting {
            profile = profile.with_setting(name, value)?;
        }
        let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
            options
                .username(&format!("kept_login_{key}"))
                .password("kept-test-password"),
            profile,
            PgPoolOptions::new().max_connections(1),
        )?;
        Ok(Self {
            admin,
            database,
            context: OperationOwner::new(Duration::from_secs(20))?.into_context(),
            key,
            expect_kept,
        })
    }

    fn keeps(&self) -> bool {
        self.expect_kept
    }

    async fn run<T>(
        &self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> std::result::Result<T, sqlx::Error>,
    ) -> Result<Outcome<T>> {
        let result = self
            .database
            .run_atomic_sql_in(&self.context, "kept.statements", work)
            .await;
        Ok(result)
    }

    // The backend, and how often it has executed `sql` as one kept statement.
    async fn executions(&self, sql: &'static str) -> Result<(i32, i64)> {
        let counted = self
            .run(async |scope| {
                sqlx::query_as(
                    "SELECT pg_backend_pid(), \
                            coalesce(sum(generic_plans + custom_plans)::bigint, 0) \
                       FROM pg_prepared_statements WHERE statement = $1",
                )
                .bind(sql)
                .fetch_one(scope.executor())
                .await
            })
            .await??;
        wait_for_idle(&self.database).await?;
        Ok(counted)
    }

    async fn close(mut self, body: Result) -> Result {
        let closed = bounded(self.database.pool().close()).await;
        let key = &self.key;
        let dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA kept_{key} CASCADE; DROP SCHEMA kept_shadow_{key} CASCADE; \
             DROP ROLE kept_login_{key}; DROP ROLE kept_{key}; DROP ROLE kept_all_{key}"
        )))
        .execute(&mut self.admin)
        .await
        .map(|_| ())
        .map_err(Into::into);
        let admin = bounded(self.admin.close())
            .await
            .and_then(|result| result.map_err(Into::into));
        combine(body, combine(closed, combine(dropped, admin)))
    }
}

async fn strings(
    sql: &mut PgScopedSql<'_>,
    query: &'static str,
) -> std::result::Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(query).fetch_all(sql.executor()).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn opted_in_checkouts_execute_a_kept_statement_again() -> Result {
    for setting in [None, Some(("app.tenant", "one"))] {
        let kept = Kept::new(setting).await?;
        let body = async {
            for _ in 0..6 {
                assert_eq!(
                    kept.run(async |sql| strings(sql, ORIGIN).await).await??,
                    ["trusted"]
                );
                wait_for_idle(&kept.database).await?;
            }
            let (_, executions) = kept.executions(ORIGIN).await?;
            assert_eq!(executions, if kept.keeps() { 6 } else { 0 });
            Ok(())
        }
        .await;
        kept.close(body).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn a_kept_statement_follows_the_next_checkout_and_its_role() -> Result {
    let kept = Kept::new(None).await?;
    let body = async {
        let shadow = format!("SET search_path = kept_shadow_{}, pg_temp", kept.key);
        let mut session = bounded(kept.database.pool().acquire()).await??;
        let first: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *session)
            .await?;
        sqlx::raw_sql("SET app.tenant = 'two'")
            .execute(&mut *session)
            .await?;
        let tenants: Vec<String> = sqlx::query_scalar(TENANTS).fetch_all(&mut *session).await?;
        assert_eq!(tenants, ["two"]);
        sqlx::raw_sql(sqlx::AssertSqlSafe(shadow))
            .execute(&mut *session)
            .await?;
        let origin: String = sqlx::query_scalar(ORIGIN).fetch_one(&mut *session).await?;
        assert_eq!(origin, "shadow");
        drop(session);
        wait_for_idle(&kept.database).await?;

        let read = async |tenant: &'static str| -> Result<(Vec<String>, Vec<String>)> {
            let rows = kept
                .run(async |sql| {
                    sqlx::query("SELECT set_config('app.tenant', $1, true)")
                        .bind(tenant)
                        .execute(sql.executor())
                        .await?;
                    Ok((strings(sql, ORIGIN).await?, strings(sql, TENANTS).await?))
                })
                .await??;
            wait_for_idle(&kept.database).await?;
            Ok(rows)
        };
        assert_eq!(
            read("one").await?,
            (vec!["trusted".into()], vec!["one".into()])
        );
        assert_eq!(read("").await?, (vec!["trusted".into()], vec![]));

        let (member, role) = (
            format!("kept_{}", kept.key),
            format!("kept_all_{}", kept.key),
        );
        let mut admin = bounded(PgConnection::connect_with(&admin_options()?)).await??;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("GRANT {role} TO {member}")))
            .execute(&mut admin)
            .await?;
        assert_eq!(read("").await?.1, ["one", "two"]);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("REVOKE {role} FROM {member}")))
            .execute(&mut admin)
            .await?;
        assert_eq!(read("").await?.1, Vec::<String>::new());
        admin.close().await?;

        let (last, executions) = kept.executions(TENANTS).await?;
        assert_eq!(last, first, "every read must use one backend");
        assert_eq!(executions, if kept.keeps() { 5 } else { 0 });
        Ok(())
    }
    .await;
    kept.close(body).await
}

fn admin_options() -> Result<PgConnectOptions> {
    Ok(super::support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn statements_the_driver_does_not_know_clear_every_kept_one() -> Result {
    for setting in [None, Some(("app.tenant", "one"))] {
        let kept = Kept::new(setting).await?;
        let body = async {
            for change in [
                "PREPARE leaked AS SELECT 1",
                "DEALLOCATE ALL",
                "DISCARD ALL",
            ] {
                kept.run(async |sql| strings(sql, ORIGIN).await).await??;
                wait_for_idle(&kept.database).await?;
                let mut session = bounded(kept.database.pool().acquire()).await??;
                sqlx::raw_sql(change).execute(&mut *session).await?;
                drop(session);
                wait_for_idle(&kept.database).await?;

                let mut session = bounded(kept.database.pool().acquire()).await??;
                require!(
                    session.cached_statements_size() == 0,
                    format!("{change} left cached statements")
                )?;
                let names: Vec<String> = sqlx::raw_sql("SELECT name FROM pg_prepared_statements")
                    .fetch_all(&mut *session)
                    .await?
                    .iter()
                    .map(|row| sqlx::Row::get(row, 0))
                    .collect();
                assert_eq!(names, Vec::<String>::new(), "after {change}");
                drop(session);
                wait_for_idle(&kept.database).await?;
                assert_eq!(
                    kept.run(async |sql| strings(sql, ORIGIN).await).await??,
                    ["trusted"]
                );
                wait_for_idle(&kept.database).await?;
            }
            Ok(())
        }
        .await;
        kept.close(body).await?;
    }

    // Parameterized profile with only connect-time apply_and_verify cached must
    // still clear on DEALLOCATE/DISCARD ALL (no 26000 self-healing bypass) and
    // must detect SQL replacement of sqlx_s_1 before executing it.
    for change in [
        "DEALLOCATE ALL",
        "DISCARD ALL",
        "DEALLOCATE sqlx_s_1; PREPARE sqlx_s_1(text[], text[], text[], text[], text[]) AS SELECT 1",
    ] {
        let kept = Kept::new(Some(("app.tenant", "one"))).await?;
        let body = async {
            let mut session = bounded(kept.database.pool().acquire()).await??;
            require!(
                session.cached_statements_size() == 1,
                "fresh connection should cache only apply_and_verify"
            )?;
            sqlx::raw_sql(change).execute(&mut *session).await?;
            drop(session);
            wait_for_idle(&kept.database).await?;

            let mut session = bounded(kept.database.pool().acquire()).await??;
            require!(
                session.cached_statements_size() == 0,
                format!("connect-only {change} bypassed cache clear")
            )?;
            let names: Vec<String> = sqlx::raw_sql("SELECT name FROM pg_prepared_statements")
                .fetch_all(&mut *session)
                .await?
                .iter()
                .map(|row| sqlx::Row::get(row, 0))
                .collect();
            assert_eq!(names, Vec::<String>::new(), "connect-only after {change}");
            drop(session);
            Ok(())
        }
        .await;
        kept.close(body).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn a_kept_pool_isolates_decision_reads_temporary_objects_and_fallbacks() -> Result {
    let kept = Kept::new(None).await?;
    let body = async {
        // Import a PgStatement prepared on a separate shadowed connection
        // (blocked, approved) and execute it on the pooled connection so its
        // cached metadata swaps column ordinals without triggering 0A000.
        let login_options = admin_options()?
            .username(&format!("kept_login_{}", kept.key))
            .password("kept-test-password");
        let mut shadow_conn = bounded(PgConnection::connect_with(&login_options)).await??;
        kept.database
            .profile()
            .reset_and_apply(&mut shadow_conn)
            .await?;
        let shadow = format!("SET search_path = kept_shadow_{}, pg_temp", kept.key);
        sqlx::raw_sql(sqlx::AssertSqlSafe(shadow))
            .execute(&mut shadow_conn)
            .await?;
        let imported = bounded(shadow_conn.prepare("SELECT * FROM flags".into_sql_str())).await??;
        shadow_conn.close().await?;

        let mut session = bounded(kept.database.pool().acquire()).await??;
        let _ = bounded(imported.query().fetch_one(&mut *session)).await??;
        let eq: bool = sqlx::query_scalar("SELECT $1 = 1.0")
            .bind(1.0_f64)
            .fetch_one(&mut *session)
            .await?;
        require!(eq, "prior checkout prepared float8 parameter")?;
        drop(session);
        wait_for_idle(&kept.database).await?;

        let approved = PgDecisionRead::within(
            &kept.database,
            &kept.context,
            Duration::from_secs(5),
            "kept.decision.describe",
        )?
        .fetch_one(PgDecisionQuery::column::<bool>(
            "SELECT * FROM flags",
            "approved",
        ))
        .await?;
        require!(
            approved,
            "PgDecisionRead reused stale column metadata from kept statement"
        )?;

        let mut session = bounded(kept.database.pool().acquire()).await??;
        let eq: bool = sqlx::query_scalar("SELECT $1 = 1.0")
            .bind(1.0_f64)
            .fetch_one(&mut *session)
            .await?;
        require!(eq, "re-cached float8 statement")?;
        drop(session);
        wait_for_idle(&kept.database).await?;

        let matched = PgDecisionRead::within(
            &kept.database,
            &kept.context,
            Duration::from_secs(5),
            "kept.decision.oid",
        )?
        .fetch_one(PgDecisionQuery::scalar::<bool>("SELECT $1 = 1.0").bind(1_i64))
        .await?;
        require!(
            matched,
            "PgDecisionRead reused float8 parameter OID for int8 bind"
        )?;

        check_unexecuted_and_direct_clearing(&kept, login_options).await
    }
    .await;
    kept.close(body).await?;
    check_temp_object_clearing().await
}

async fn check_unexecuted_and_direct_clearing(
    kept: &Kept,
    login_options: PgConnectOptions,
) -> Result {
    // Unexecuted prepare() (0 generic / 0 custom plans, like a cancelled Parse
    // orphan) must clear statements on release rather than passing count checks.
    let mut session = bounded(kept.database.pool().acquire()).await??;
    bounded(session.prepare("SELECT 2".into_sql_str())).await??;
    drop(session);
    wait_for_idle(&kept.database).await?;
    let mut session = bounded(kept.database.pool().acquire()).await??;
    require!(
        session.cached_statements_size() == 0,
        "unexecuted prepared statement must clear cache on release"
    )?;
    let count: i64 = sqlx::raw_sql("SELECT count(*) FROM pg_prepared_statements")
        .fetch_one(&mut *session)
        .await
        .map(|row| sqlx::Row::get(&row, 0))?;
    require!(count == 0, "unexecuted prepared statement survived release")?;
    drop(session);
    wait_for_idle(&kept.database).await?;

    let mut direct = bounded(PgConnection::connect_with(&login_options)).await??;
    kept.database.profile().reset_and_apply(&mut direct).await?;
    let _: String = sqlx::query_scalar(ORIGIN).fetch_one(&mut direct).await?;
    require!(direct.cached_statements_size() > 0, "statement prepared")?;
    kept.database.profile().reset_and_apply(&mut direct).await?;
    require!(
        direct.cached_statements_size() == 0,
        "direct reset_and_apply must clear statements"
    )?;
    direct.close().await?;

    let zero_cache = batter_sqlx::low_level::connect_profiled_pool_lazy(
        login_options.statement_cache_capacity(0),
        kept.database.profile().clone(),
        PgPoolOptions::new().max_connections(1),
    )?;
    let disabled = PgDecisionRead::within(
        &zero_cache,
        &kept.context,
        Duration::from_secs(5),
        "kept.decision.disabled",
    )?
    .fetch_one(PgDecisionQuery::scalar::<i64>("SELECT 1::bigint"))
    .await;
    zero_cache.pool().close().await;
    require!(
        matches!(disabled, Err(PgDecisionError::StatementCacheDisabled)),
        format!("zero-capacity kept pool must fail closed: {disabled:?}")
    )
}

async fn check_temp_object_clearing() -> Result {
    for setting in [None, Some(("app.tenant", "one"))] {
        let kept = Kept::new(setting).await?;
        let body = async {
            assert!(
                kept.run(async |sql| {
                    sqlx::raw_sql(
                        "CREATE TEMP TABLE temp_flags (blocked boolean, approved boolean); \
                         INSERT INTO temp_flags VALUES (false, true)",
                    )
                    .execute(sql.executor())
                    .await?;
                    sqlx::query_scalar::<_, bool>("SELECT approved FROM temp_flags")
                        .fetch_one(sql.executor())
                        .await
                })
                .await??
            );
            wait_for_idle(&kept.database).await?;

            let mut session = bounded(kept.database.pool().acquire()).await??;
            require!(
                session.cached_statements_size() == 0,
                "checkout touching pg_temp must clear cached statements"
            )?;
            let count: i64 = sqlx::raw_sql("SELECT count(*) FROM pg_prepared_statements")
                .fetch_one(&mut *session)
                .await
                .map(|row| sqlx::Row::get(&row, 0))?;
            require!(
                count == 0,
                "checkout touching pg_temp left server statements"
            )?;
            drop(session);
            wait_for_idle(&kept.database).await?;

            for _ in 0..2 {
                assert_eq!(
                    kept.run(async |sql| strings(sql, ORIGIN).await).await??,
                    ["trusted"]
                );
                wait_for_idle(&kept.database).await?;
            }
            let (_, executions) = kept.executions(ORIGIN).await?;
            assert_eq!(executions, if kept.keeps() { 2 } else { 0 });
            Ok(())
        }
        .await;
        kept.close(body).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn a_changed_result_type_fails_a_kept_statement_once() -> Result {
    let mut kept = Kept::new(None).await?;
    let body = async {
        let read = "SELECT origin::text, items.* FROM items";
        let first = async |sql: &mut PgScopedSql<'_>| {
            sqlx::query_scalar::<_, String>(read)
                .fetch_one(sql.executor())
                .await
        };
        assert_eq!(kept.run(first).await??, "trusted");
        wait_for_idle(&kept.database).await?;
        let alter = format!("ALTER TABLE kept_{}.items ADD COLUMN added int", kept.key);
        sqlx::raw_sql(sqlx::AssertSqlSafe(alter))
            .execute(&mut kept.admin)
            .await?;
        let changed = kept.run(first).await?;
        if kept.keeps() {
            let Err(OperationError::Failed(PgAtomicError::Rejected(PgScopeError::Application(
                error,
            )))) = changed
            else {
                panic!("the kept statement must fail inside its transaction: {changed:?}");
            };
            let code = error.as_database_error().and_then(|error| error.code());
            assert_eq!(code.as_deref(), Some("0A000"));
        } else {
            assert_eq!(changed?, "trusted");
        }
        assert_eq!(kept.run(first).await??, "trusted");
        Ok(())
    }
    .await;
    kept.close(body).await
}
