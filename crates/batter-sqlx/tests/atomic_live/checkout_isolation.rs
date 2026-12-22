use super::{
    fixture,
    profiled_atomic::wait_for_idle,
    support::{Result, bounded, combine, observe, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgProfiledPool, PgQueryHandle, PgSessionProfile, PgSessionTimeouts};
use sqlx::{
    Connection, PgConnection, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::time::Duration;

#[derive(Clone, Copy, Eq, PartialEq)]
enum DirtyExit {
    Idle,
    OpenTransaction,
    AbortedTransaction,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProfileMode {
    InlineAppName,
    ParameterizedCustom,
}

struct IsolationFixture {
    login: String,
    effective: String,
    other: String,
    trusted_schema: String,
    shadow_schema: String,
    special_schema: String,
}

impl IsolationFixture {
    fn new(suffix: &str) -> Self {
        Self {
            login: format!("iso_login_{suffix}"),
            effective: format!("iso_eff_{suffix}"),
            other: format!("iso_other_{suffix}"),
            trusted_schema: format!("iso_trusted_{suffix}"),
            shadow_schema: format!("iso_shadow_{suffix}"),
            special_schema: format!(r#"iso_q'b\_{suffix}"#),
        }
    }

    async fn setup(&self, admin: &mut PgConnection) -> Result {
        let (login, eff, other, trusted, shadow, special) = (
            &self.login,
            &self.effective,
            &self.other,
            &self.trusted_schema,
            &self.shadow_schema,
            quote_ident(&self.special_schema),
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE ROLE {login} LOGIN PASSWORD 'iso-test-password'; \
             CREATE ROLE {eff}; CREATE ROLE {other}; \
             GRANT {eff} TO {login} WITH INHERIT FALSE, SET TRUE; \
             GRANT {other} TO {login} WITH INHERIT FALSE, SET TRUE; \
             CREATE SCHEMA {trusted}; CREATE SCHEMA {shadow}; CREATE SCHEMA {special}; \
             GRANT USAGE ON SCHEMA {trusted}, {shadow}, {special} TO {eff}, {other}; \
             CREATE TABLE {trusted}.items (origin text NOT NULL); \
             INSERT INTO {trusted}.items VALUES ('trusted'); \
             CREATE TABLE {shadow}.items (origin text NOT NULL); \
             INSERT INTO {shadow}.items VALUES ('shadow'); \
             GRANT SELECT ON {trusted}.items, {shadow}.items TO {eff}, {other}; \
             CREATE SEQUENCE {trusted}.iso_seq; \
             GRANT USAGE ON SEQUENCE {trusted}.iso_seq TO {eff}, {other}; \
             CREATE FUNCTION {trusted}.item_origin() RETURNS text LANGUAGE plpgsql AS \
                 'BEGIN RETURN (SELECT origin FROM items); END'; \
             CREATE TABLE {trusted}.guarded (tenant text NOT NULL); \
             INSERT INTO {trusted}.guarded VALUES ('expected-tenant'), ('spoofed'); \
             ALTER TABLE {trusted}.guarded ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY own_tenant ON {trusted}.guarded TO {eff} \
                 USING (tenant = current_setting('app.tenant', true)); \
             CREATE POLICY every_tenant ON {trusted}.guarded TO {other} USING (true); \
             GRANT SELECT ON {trusted}.guarded TO {eff}, {other}; \
             CREATE FUNCTION {trusted}.visible_tenants() RETURNS text[] LANGUAGE plpgsql AS \
                 'BEGIN RETURN ARRAY(SELECT tenant FROM {trusted}.guarded ORDER BY tenant); END'; \
             CREATE FUNCTION {trusted}.visible_tenants_by_role() RETURNS text[] LANGUAGE plpgsql AS \
                 'BEGIN RETURN ARRAY(SELECT tenant FROM {trusted}.guarded ORDER BY tenant); END'; \
             CREATE SEQUENCE {trusted}.planned; \
             GRANT USAGE ON SEQUENCE {trusted}.planned TO {eff}; \
             CREATE FUNCTION {trusted}.count_planning() RETURNS bigint IMMUTABLE LANGUAGE plpgsql AS \
                 'BEGIN RETURN nextval(''{trusted}.planned''); END'; \
             CREATE FUNCTION {trusted}.planned_read() RETURNS bigint LANGUAGE plpgsql AS \
                 'BEGIN RETURN (SELECT count(*) FROM {trusted}.items \
                                 WHERE {trusted}.count_planning() > 0); END'; \
             CREATE FUNCTION {trusted}.planned_sql_read() RETURNS bigint LANGUAGE sql AS \
                 'SELECT count(*) FROM {trusted}.items WHERE {trusted}.count_planning() > 0'"
        )))
        .execute(admin)
        .await?;
        Ok(())
    }

    async fn cleanup(&self, admin: &mut PgConnection) -> Result {
        let special = quote_ident(&self.special_schema);
        let sql = format!(
            "DROP SCHEMA IF EXISTS {}, {}, {special} CASCADE; DROP ROLE IF EXISTS {}, {}, {}",
            self.trusted_schema, self.shadow_schema, self.login, self.effective, self.other
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(admin)
            .await?;
        Ok(())
    }

    fn profile(&self, mode: ProfileMode) -> Result<PgSessionProfile> {
        let s = Duration::from_secs;
        let profile = PgSessionProfile::new(
            &self.login,
            &self.effective,
            vec![self.trusted_schema.clone(), self.special_schema.clone()],
            PgSessionTimeouts::new(s(7), s(2), s(5), s(11))?,
        )?
        .with_application_name(r#"iso'app\1"#)?;
        match mode {
            ProfileMode::InlineAppName => Ok(profile),
            ProfileMode::ParameterizedCustom => Ok(profile
                .with_setting("app.tenant", "expected-tenant")?
                .with_setting("timezone", "UTC")?),
        }
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn contaminate_checkout(
    connection: &mut PgConnection,
    iso: &IsolationFixture,
    key: i64,
    exit: DirtyExit,
) -> Result<i32> {
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *connection)
        .await?;
    // Prepare a SQLx cached statement under a shadowed search_path, then
    // restore search_path before releasing; only clearing both client and
    // server prepared statements prevents the next checkout reading shadow.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET search_path = {}, pg_temp",
        iso.shadow_schema
    )))
    .execute(&mut *connection)
    .await?;
    let shadowed: String = sqlx::query_scalar("SELECT origin FROM items")
        .fetch_one(&mut *connection)
        .await?;
    require!(
        shadowed == "shadow",
        "shadowed query did not resolve to shadow schema"
    )?;
    let item_origin = format!("SELECT {}.item_origin()", iso.trusted_schema);
    let shadowed: String = sqlx::query_scalar(sqlx::AssertSqlSafe(item_origin))
        .fetch_one(&mut *connection)
        .await?;
    require!(
        shadowed == "shadow",
        "routine plan did not resolve to shadow schema"
    )?;

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET search_path = {}, {}, pg_temp; \
         CREATE TEMP TABLE leaked_temp(id int); \
         CREATE TEMP VIEW leaked_view AS SELECT 1 AS v; \
         CREATE FUNCTION pg_temp.leaked_fn() RETURNS int LANGUAGE SQL AS 'SELECT 1'; \
         DECLARE leaked_cursor CURSOR WITH HOLD FOR SELECT 1; \
         LISTEN leaked_channel; PREPARE leaked_sql_stmt AS SELECT 99; \
         SELECT pg_advisory_lock({key}); SELECT nextval('{trusted}.iso_seq'); \
         SET app.leaked = 'dirty'; SET app.tenant = 'spoofed'; \
         SET application_name = 'spoofed'; SET timezone = 'Europe/Prague'; \
         SET statement_timeout = '99s'; SET lock_timeout = '99s'; \
         SET idle_in_transaction_session_timeout = '99s'; SET transaction_timeout = '99s'; \
         SET default_transaction_isolation = 'serializable'; \
         SET default_transaction_read_only = on; SET default_transaction_deferrable = on; \
         SET row_security = off; SET standard_conforming_strings = off; SET backslash_quote = off",
        quote_ident(&iso.trusted_schema),
        quote_ident(&iso.special_schema),
        trusted = iso.trusted_schema,
    )))
    .execute(&mut *connection)
    .await?;

    let dirty: (bool, bool, bool, bool, i64, i64, bool) = sqlx::query_as(
        "SELECT to_regclass('pg_temp.leaked_temp') IS NOT NULL, \
                to_regclass('pg_temp.leaked_view') IS NOT NULL, \
                to_regprocedure('pg_temp.leaked_fn()') IS NOT NULL, \
                EXISTS (SELECT 1 FROM pg_cursors WHERE name = 'leaked_cursor'), \
                (SELECT count(*) FROM pg_listening_channels()), \
                (SELECT count(*) FROM pg_prepared_statements WHERE name = 'leaked_sql_stmt'), \
                currval($1::regclass) > 0",
    )
    .bind(format!("{}.iso_seq", iso.trusted_schema))
    .fetch_one(&mut *connection)
    .await?;
    assert_eq!(
        dirty,
        (true, true, true, true, 1, 1, true),
        "contamination state was not established before release"
    );

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {}", iso.other)))
        .execute(&mut *connection)
        .await?;
    let spoofed_role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&mut *connection)
        .await?;
    assert_eq!(
        spoofed_role, iso.other,
        "spoofed role was not established before release"
    );
    plan_for_another_role_and_tenant(connection, iso).await?;

    match exit {
        DirtyExit::Idle => {}
        DirtyExit::OpenTransaction => {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "BEGIN READ WRITE; \
                 SELECT pg_advisory_xact_lock({xact_key}); \
                 DECLARE tx_cursor CURSOR FOR SELECT 1",
                xact_key = key + 10_000,
            )))
            .execute(&mut *connection)
            .await?;
        }
        DirtyExit::AbortedTransaction => {
            sqlx::raw_sql("BEGIN").execute(&mut *connection).await?;
            let failed = sqlx::query("SELECT 1 / 0").execute(&mut *connection).await;
            require!(failed.is_err(), "aborted transaction setup must fail")?;
        }
    }
    Ok(pid)
}

// Leaves one routine planned for the profile's role under another tenant and
// a separate routine planned for a permissive role before releasing.
// Neither role may read the table while row_security is off.
async fn plan_for_another_role_and_tenant(
    connection: &mut PgConnection,
    iso: &IsolationFixture,
) -> Result {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET row_security = on; SET ROLE {}",
        iso.effective
    )))
    .execute(&mut *connection)
    .await?;
    let another_tenant = visible_tenants(&mut *connection, iso, "visible_tenants").await?;
    assert_eq!(another_tenant, ["spoofed"]);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {}", iso.other)))
        .execute(&mut *connection)
        .await?;
    let every_tenant = visible_tenants(&mut *connection, iso, "visible_tenants_by_role").await?;
    assert_eq!(every_tenant, ["expected-tenant", "spoofed"]);
    sqlx::raw_sql("SET row_security = off")
        .execute(&mut *connection)
        .await?;
    Ok(())
}

async fn visible_tenants(
    executor: impl sqlx::PgExecutor<'_>,
    iso: &IsolationFixture,
    routine: &str,
) -> std::result::Result<Vec<String>, sqlx::Error> {
    let sql = format!("SELECT {}.{routine}()", iso.trusted_schema);
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(executor)
        .await
}

async fn assert_clean_atomic_state(
    sql: &mut batter_sqlx::PgScopedSql<'_>,
    iso: &IsolationFixture,
    mode: ProfileMode,
) -> std::result::Result<(i32, String), sqlx::Error> {
    let (reused, session): (i32, Vec<String>) = sqlx::query_as(
        "SELECT pg_backend_pid(), ARRAY[session_user::text, current_user::text, \
                current_setting('application_name'), \
                current_setting('standard_conforming_strings'), \
                current_setting('backslash_quote'), \
                coalesce(current_setting('app.leaked', true), ''), \
                current_setting('statement_timeout'), current_setting('lock_timeout'), \
                current_setting('idle_in_transaction_session_timeout'), \
                current_setting('transaction_timeout'), \
                current_setting('default_transaction_isolation'), \
                current_setting('default_transaction_read_only'), \
                current_setting('default_transaction_deferrable'), \
                current_setting('row_security')]",
    )
    .fetch_one(sql.executor())
    .await?;
    assert_eq!(
        session,
        vec![
            iso.login.as_str(),
            iso.effective.as_str(),
            r#"iso'app\1"#,
            "on",
            "safe_encoding",
            "",
            "7s",
            "2s",
            "5s",
            "11s",
            "read committed",
            "off",
            "off",
            "on",
        ],
        "session identity, GUCs, timeouts, or policy defaults drifted across checkout"
    );
    let resources: (bool, bool, bool, Vec<String>, i64, i64) = sqlx::query_as(
        "SELECT to_regclass('pg_temp.leaked_temp') IS NULL, \
                to_regclass('pg_temp.leaked_view') IS NULL, \
                to_regprocedure('pg_temp.leaked_fn()') IS NULL, \
                ARRAY(SELECT name FROM pg_cursors WHERE name <> '' ORDER BY name), \
                (SELECT count(*) FROM pg_listening_channels()), \
                (SELECT count(*) FROM pg_prepared_statements WHERE from_sql)",
    )
    .fetch_one(sql.executor())
    .await?;
    assert_eq!(
        resources,
        (true, true, true, Vec::<String>::new(), 0, 0),
        "session resources leaked across checkout"
    );
    if mode == ProfileMode::ParameterizedCustom {
        let custom: (String, String) =
            sqlx::query_as("SELECT current_setting('app.tenant'), current_setting('timezone')")
                .fetch_one(sql.executor())
                .await?;
        assert_eq!(
            custom,
            ("expected-tenant".into(), "UTC".into()),
            "custom session settings drifted across checkout"
        );
    }
    let own_tenant: &[&str] = match mode {
        ProfileMode::InlineAppName => &[],
        ProfileMode::ParameterizedCustom => &["expected-tenant"],
    };
    for routine in ["visible_tenants", "visible_tenants_by_role"] {
        assert_eq!(
            visible_tenants(sql.executor(), iso, routine).await?,
            own_tenant,
            "a plan kept its earlier role or tenant across checkout ({routine})"
        );
    }
    let item_origin = format!("SELECT {}.item_origin()", iso.trusted_schema);
    let planned_origin: String = sqlx::query_scalar(sqlx::AssertSqlSafe(item_origin))
        .fetch_one(sql.executor())
        .await?;
    assert_eq!(
        planned_origin, "trusted",
        "a plan kept its earlier search_path across checkout"
    );
    // Must match the exact SQL text cached under shadow_schema in contaminate_checkout.
    let origin: String = sqlx::query_scalar("SELECT origin FROM items")
        .fetch_one(sql.executor())
        .await?;
    Ok((reused, origin))
}

async fn assert_clean_checkout(
    database: &PgProfiledPool,
    observer: &mut PgConnection,
    iso: &IsolationFixture,
    key: i64,
    expected_pid: i32,
    mode: ProfileMode,
) -> Result {
    // Assert client and server statement caches are empty right after release
    // (PostgreSQL auto-replans on search_path changes).
    let mut probe = bounded(database.pool().acquire()).await??;
    require!(probe.cached_statements_size() == 0, "client cache leaked")?;
    let prepared: i64 = sqlx::raw_sql("SELECT count(*) FROM pg_catalog.pg_prepared_statements")
        .fetch_one(&mut *probe)
        .await?
        .try_get(0)?;
    require!(prepared == 0, "server prepared statements leaked")?;
    drop(probe);
    wait_for_idle(database).await?;

    let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
    let (reused_pid, origin) = database
        .run_atomic_in(&context, "iso.verify", async |scope| {
            scope
                .application(async |sql| assert_clean_atomic_state(sql, iso, mode).await)
                .await
        })
        .await?;
    require!(
        reused_pid == expected_pid,
        "isolation check must exercise physical connection reuse"
    )?;
    require!(
        origin == "trusted",
        "cached statement from shadowed search_path leaked across checkout"
    )?;
    wait_for_idle(database).await?;

    let mut conn = bounded(database.pool().acquire()).await??;
    let currval_code = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
        "SELECT currval('{}.iso_seq')",
        iso.trusted_schema
    )))
    .fetch_one(&mut *conn)
    .await
    .err()
    .and_then(|e| e.into_database_error())
    .and_then(|e| e.code().map(std::borrow::Cow::into_owned));
    require!(
        currval_code.as_deref() == Some("55000"),
        "sequence currval cache survived checkout reset"
    )?;
    drop(conn);
    wait_for_idle(database).await?;

    let locks_free: bool = sqlx::query_scalar(
        "SELECT (CASE WHEN pg_try_advisory_lock($1) THEN pg_advisory_unlock($1) ELSE false END) \
         AND (CASE WHEN pg_try_advisory_lock($2) THEN pg_advisory_unlock($2) ELSE false END)",
    )
    .bind(key)
    .bind(key + 10_000)
    .fetch_one(&mut *observer)
    .await?;
    require!(locks_free, "advisory lock survived checkout reset")?;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_checkout_clears_every_session_resource_and_role_across_reuse() -> Result {
    let mut fixture = fixture().await?;
    let options: PgConnectOptions = super::support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let iso = IsolationFixture::new(&suffix);
    let body = async {
        iso.setup(&mut admin).await?;
        let login_options = options.username(&iso.login).password("iso-test-password");
        for mode in [ProfileMode::InlineAppName, ProfileMode::ParameterizedCustom] {
            let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
                login_options.clone(),
                iso.profile(mode)?,
                PgPoolOptions::new().max_connections(1),
            )?;
            let check = async {
                for (offset, exit) in [
                    (0_i64, DirtyExit::Idle),
                    (1_i64, DirtyExit::OpenTransaction),
                    (2_i64, DirtyExit::AbortedTransaction),
                ] {
                    let key = fixture.key + 100 + offset;
                    let mut conn = bounded(database.pool().acquire()).await??;
                    let pid = contaminate_checkout(&mut conn, &iso, key, exit).await?;
                    drop(conn);
                    wait_for_idle(&database).await?;
                    assert_clean_checkout(&database, &mut fixture.observer, &iso, key, pid, mode)
                        .await?;
                }
                Ok(())
            }
            .await;
            combine(check, bounded(database.pool().close()).await)?;
        }
        Ok(())
    }
    .await;
    let cleanup = iso.cleanup(&mut admin).await;
    let close = bounded(admin.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    fixture.finish(combine(body, combine(cleanup, close))).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_checkout_keeps_routine_plans_across_reuse() -> Result {
    let fixture = fixture().await?;
    let options: PgConnectOptions = super::support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let iso = IsolationFixture::new(&uuid::Uuid::new_v4().simple().to_string());
    let body = async {
        iso.setup(&mut admin).await?;
        let read = format!(
            "SELECT pg_backend_pid(), {t}.planned_read(), {t}.planned_sql_read()",
            t = iso.trusted_schema
        );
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
                .is_some_and(|r| {
                    r.as_bytes()
                        .first()
                        .is_none_or(|b| !b.is_ascii_alphanumeric())
                }),
            _ => false,
        };
        // The planner folds the immutable call, so the sequence counts plans.
        let plans = format!("SELECT last_value FROM {}.planned", iso.trusted_schema);
        for mode in [ProfileMode::InlineAppName, ProfileMode::ParameterizedCustom] {
            let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
                options
                    .clone()
                    .username(&iso.login)
                    .password("iso-test-password"),
                iso.profile(mode)?,
                PgPoolOptions::new().max_connections(1),
            )?;
            let check = async {
                let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
                let mut seen = Vec::new();
                for _ in 0..3 {
                    let (pid, plpgsql_rows, sql_rows): (i32, i64, i64) = database
                        .run_atomic_in(&context, "iso.planned", async |scope| {
                            scope
                                .application(async |sql| {
                                    sqlx::query_as(sqlx::AssertSqlSafe(read.clone()))
                                        .fetch_one(sql.executor())
                                        .await
                                })
                                .await
                        })
                        .await?;
                    assert_eq!(
                        (plpgsql_rows, sql_rows),
                        (1, 1),
                        "planned routines must return the trusted row"
                    );
                    wait_for_idle(&database).await?;
                    let planned: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(plans.clone()))
                        .fetch_one(&mut admin)
                        .await?;
                    seen.push((pid, planned));
                }
                let one_backend = seen.iter().all(|(pid, _)| *pid == seen[0].0);
                require!(one_backend, "each checkout must reuse the backend")?;
                let plans: Vec<i64> = seen.iter().map(|(_, planned)| *planned).collect();
                if expect_kept {
                    assert_eq!(plans, [plans[0]; 3], "a reused backend planned again");
                } else {
                    assert!(
                        plans.is_sorted_by(|a, b| a < b),
                        "a plan was kept: {plans:?}"
                    );
                }
                Ok(())
            }
            .await;
            combine(check, bounded(database.pool().close()).await)?;
        }
        Ok(())
    }
    .await;
    let cleanup = iso.cleanup(&mut admin).await;
    let close = bounded(admin.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    fixture.finish(combine(body, combine(cleanup, close))).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_checkout_applies_a_lost_membership_to_a_planned_routine() -> Result {
    let fixture = fixture().await?;
    let options: PgConnectOptions = super::support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let iso = IsolationFixture::new(&uuid::Uuid::new_v4().simple().to_string());
    let body = async {
        iso.setup(&mut admin).await?;
        let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
            options.username(&iso.login).password("iso-test-password"),
            iso.profile(ProfileMode::InlineAppName)?,
            PgPoolOptions::new().max_connections(1),
        )?;
        let check = async {
            let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
            let mut pids = Vec::new();
            for (change, expected) in [
                (
                    "GRANT {other} TO {eff}",
                    &["expected-tenant", "spoofed"][..],
                ),
                ("REVOKE {other} FROM {eff}", &[][..]),
                (
                    "ALTER ROLE {eff} BYPASSRLS",
                    &["expected-tenant", "spoofed"][..],
                ),
                ("ALTER ROLE {eff} NOBYPASSRLS", &[][..]),
            ] {
                let change = change
                    .replace("{other}", &iso.other)
                    .replace("{eff}", &iso.effective);
                sqlx::raw_sql(sqlx::AssertSqlSafe(change.clone()))
                    .execute(&mut admin)
                    .await?;
                let (pid, rows) = database
                    .run_atomic_in(&context, "iso.membership", async |scope| {
                        scope
                            .application(async |sql| {
                                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                                    .fetch_one(sql.executor())
                                    .await?;
                                Ok::<_, sqlx::Error>((
                                    pid,
                                    visible_tenants(sql.executor(), &iso, "visible_tenants")
                                        .await?,
                                ))
                            })
                            .await
                    })
                    .await?;
                assert_eq!(
                    rows, expected,
                    "a plan kept stale RLS authority after {change}"
                );
                pids.push(pid);
                wait_for_idle(&database).await?;
            }
            require!(
                pids.iter().all(|pid| *pid == pids[0]),
                "all authority checks must use one backend"
            )?;
            Ok(())
        }
        .await;
        combine(check, bounded(database.pool().close()).await)
    }
    .await;
    let cleanup = iso.cleanup(&mut admin).await;
    let close = bounded(admin.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    fixture.finish(combine(body, combine(cleanup, close))).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_checkout_clears_session_authorization_and_replaces_dead_idle_backend() -> Result {
    let mut fixture = fixture().await?;
    let options = fixture.pool.connect_options().as_ref().clone();
    let login = options.get_username().to_owned();
    let other = format!("iso_auth_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE {other}")))
        .execute(&mut fixture.observer)
        .await?;
    let profile = PgSessionProfile::for_connect_options(
        &options,
        &login,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )?
    .with_application_name("dead-backend-check")?;
    let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
        options,
        profile,
        PgPoolOptions::new().max_connections(1),
    )?;
    let body = async {
        let mut conn = bounded(database.pool().acquire()).await??;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SET SESSION AUTHORIZATION {other}"
        )))
        .execute(&mut *conn)
        .await?;
        let (original_pid, s_user, c_user): (i32, String, String) =
            sqlx::query_as("SELECT pg_backend_pid(), session_user::text, current_user::text")
                .fetch_one(&mut *conn)
                .await?;
        require!(
            (s_user, c_user) == (other.clone(), other.clone()),
            "session_user must change"
        )?;
        drop(conn);
        wait_for_idle(&database).await?;

        let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
        let queries = PgQueryHandle::within(
            database.pool(),
            &context,
            Duration::from_secs(5),
            "iso.auth",
            std::convert::identity,
        )?;
        let auth: Vec<String> = queries
            .fetch_one(sqlx::query_scalar::<_, Vec<String>>(
                "SELECT ARRAY[pg_backend_pid()::text, session_user::text, current_user::text]",
            ))
            .await?;
        assert_eq!(
            auth,
            vec![original_pid.to_string(), login.clone(), login],
            "session authorization leaked or backend was not reused"
        );
        wait_for_idle(&database).await?;

        // Without test_before_acquire ping, terminating an idle backend must
        // fail verify_idle and transparently open a fresh profiled backend.
        let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(original_pid)
            .fetch_one(&mut fixture.observer)
            .await?;
        require!(terminated, "observer must terminate idle backend")?;
        observe("terminated idle backend did not exit", async || {
            let alive: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)")
                    .bind(original_pid)
                    .fetch_one(&mut fixture.observer)
                    .await?;
            Ok((!alive).then_some(()))
        })
        .await?;

        let (replacement_pid, app_name): (i32, String) = database
            .run_atomic_in(&context, "iso.replacement", async |scope| {
                scope
                    .application(async |sql| {
                        sqlx::query_as::<_, (i32, String)>(
                            "SELECT pg_backend_pid(), current_setting('application_name')",
                        )
                        .fetch_one(sql.executor())
                        .await
                    })
                    .await
            })
            .await?;
        require!(
            replacement_pid != original_pid,
            "terminated idle backend must be replaced"
        )?;
        assert_eq!(
            app_name, "dead-backend-check",
            "replacement backend did not apply profile"
        );
        Ok(())
    }
    .await;
    let close = bounded(database.pool().close()).await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP ROLE IF EXISTS {other}")))
        .execute(&mut fixture.observer)
        .await
        .map(|_| ())
        .map_err(Into::into);
    fixture.finish(combine(body, combine(close, cleanup))).await
}
