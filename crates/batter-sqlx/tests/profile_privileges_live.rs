//! Live PostgreSQL checks that profiles use effective role function privileges.
#[allow(dead_code, reason = "shared support; this crate uses part of it")]
mod support;

use batter_sqlx::{PgSessionProfile, PgSessionTimeouts};
use sqlx::{Connection, PgConnection, postgres::PgPoolOptions};
use support::{Result, bounded, combine, require};

// This target runs separately from atomic_live: the function ACL is shared by
// every session in the supplied admin database. Never run it beside other live
// targets using that database. scripts/sqlx_live.py runs targets serially.
#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiles_use_effective_role_function_permissions() -> Result {
    let options = support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let login = format!("profile_login_{suffix}");
    let role = format!("profile_role_{suffix}");
    let schema = format!("profile_schema_{suffix}");
    let public_execute: Option<bool> = sqlx::query_scalar(
        "SELECT acl.is_grantable FROM pg_catalog.pg_proc p, LATERAL \
         pg_catalog.aclexplode(COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))) acl \
         WHERE p.oid = 'pg_catalog.set_config(text,text,boolean)'::regprocedure \
         AND acl.grantee = 0 AND acl.privilege_type = 'EXECUTE'",
    )
    .fetch_optional(&mut admin)
    .await?;
    let setup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {login} LOGIN PASSWORD 'profile-regression-password'; \
         CREATE ROLE {role}; CREATE SCHEMA {schema}; \
         GRANT USAGE ON SCHEMA {schema} TO {role}; \
         GRANT {role} TO {login} WITH INHERIT FALSE, SET TRUE; \
         REVOKE EXECUTE ON FUNCTION pg_catalog.set_config(text,text,boolean) FROM PUBLIC; \
         GRANT EXECUTE ON FUNCTION pg_catalog.set_config(text,text,boolean) TO {role}"
    )))
    .execute(&mut admin)
    .await;
    let body = async {
        setup?;
        let rights: (bool, bool, bool) = sqlx::query_as(
            "SELECT has_function_privilege($1::text, 'pg_catalog.set_config(text,text,boolean)', 'EXECUTE'), \
             has_function_privilege($2::text, 'pg_catalog.set_config(text,text,boolean)', 'EXECUTE'), \
             pg_has_role($1::text, $2::text, 'USAGE')",
        ).bind(&login).bind(&role).fetch_one(&mut admin).await?;
        require!(rights == (false, true, false), "function grant must belong only to the effective role")?;
        let login_options = options.username(&login).password("profile-regression-password");
        check_profiles(login_options, &login, &role, &schema).await
    }.await;
    let restore = match public_execute {
        Some(true) => {
            "GRANT EXECUTE ON FUNCTION pg_catalog.set_config(text,text,boolean) TO PUBLIC WITH GRANT OPTION;"
        }
        Some(false) => {
            "GRANT EXECUTE ON FUNCTION pg_catalog.set_config(text,text,boolean) TO PUBLIC;"
        }
        None => "",
    };
    let cleanup = restore_then_cleanup(
        &mut admin,
        restore,
        &format!(
            "REVOKE EXECUTE ON FUNCTION pg_catalog.set_config(text,text,boolean) FROM {role}; \
         DROP SCHEMA IF EXISTS {schema}; DROP ROLE IF EXISTS {login}; DROP ROLE IF EXISTS {role}"
        ),
    )
    .await;
    let close = bounded(admin.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    combine(body, combine(cleanup, close))
}

async fn restore_then_cleanup(admin: &mut PgConnection, restore: &str, cleanup: &str) -> Result {
    let restored = bounded(sqlx::raw_sql(sqlx::AssertSqlSafe(restore)).execute(&mut *admin))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into));
    let removed = bounded(sqlx::raw_sql(sqlx::AssertSqlSafe(cleanup)).execute(admin))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into));
    combine(restored, removed)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn function_acl_restore_survives_fixture_drop_failure() -> Result {
    let options = support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let schema = format!("profile_cleanup_{}", uuid::Uuid::new_v4().simple());
    let body = async {
        bounded(
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE SCHEMA {schema}; \
             CREATE FUNCTION {schema}.marker() RETURNS int LANGUAGE SQL AS 'SELECT 1'; \
             REVOKE EXECUTE ON FUNCTION {schema}.marker() FROM PUBLIC"
            )))
            .execute(&mut admin),
        )
        .await??;
        let result = restore_then_cleanup(
            &mut admin,
            &format!("GRANT EXECUTE ON FUNCTION {schema}.marker() TO PUBLIC;"),
            &format!("DROP SCHEMA {schema}"),
        )
        .await;
        require!(result.is_err(), "nonempty fixture schema drop must fail")?;
        let restored: bool = bounded(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_proc p, LATERAL \
             pg_catalog.aclexplode(p.proacl) acl \
             WHERE p.oid = $1::regprocedure AND acl.grantee = 0 \
             AND acl.privilege_type = 'EXECUTE')",
            )
            .bind(format!("{schema}.marker()"))
            .fetch_one(&mut admin),
        )
        .await??;
        require!(
            restored,
            "fixture-drop failure must not undo acknowledged ACL restoration",
        )
    }
    .await;
    let cleanup = bounded(
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .execute(&mut admin),
    )
    .await
    .and_then(|result| result.map(|_| ()).map_err(Into::into));
    let close = bounded(admin.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    combine(body, combine(cleanup, close))
}

async fn check_profiles(
    options: sqlx::postgres::PgConnectOptions,
    login: &str,
    role: &str,
    schema: &str,
) -> Result {
    let profile = PgSessionProfile::new(
        login,
        role,
        vec![schema.into()],
        PgSessionTimeouts::disabled(),
    )?
    .with_setting("app.tenant", "restricted")?;
    let mut connection = bounded(PgConnection::connect_with(&options)).await??;
    let apply = bounded(profile.reset_and_apply(&mut connection))
        .await
        .and_then(|result| result.map_err(Into::into));
    let close = bounded(connection.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    combine(apply, close)?;
    let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
        options,
        profile,
        PgPoolOptions::new().max_connections(1),
    )?;
    let body = async {
        let mut original = None;
        for _ in 0..2 {
            let mut connection = bounded(database.pool().acquire()).await??;
            let (pid, effective, tenant): (i32, String, String) = sqlx::query_as(
                "SELECT pg_backend_pid(), current_user::text, current_setting('app.tenant')",
            )
            .fetch_one(&mut *connection)
            .await?;
            require!(
                effective == role && tenant == "restricted",
                "profile policy was not applied",
            )?;
            require!(
                *original.get_or_insert(pid) == pid,
                "idle acquisition must reuse the session",
            )?;
            drop(connection);
            bounded(async {
                while database.pool().num_idle() != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        Ok(())
    }
    .await;
    combine(body, bounded(database.pool().close()).await)
}

async fn public_execute_grant(admin: &mut PgConnection, regproc: &str) -> Result<Option<bool>> {
    Ok(sqlx::query_scalar(
        "SELECT acl.is_grantable FROM pg_catalog.pg_proc p, LATERAL \
         pg_catalog.aclexplode(COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))) acl \
         WHERE p.oid = $1::regprocedure AND acl.grantee = 0 AND acl.privilege_type = 'EXECUTE'",
    )
    .bind(regproc)
    .fetch_optional(admin)
    .await?)
}

fn restore_public_execute(regproc: &str, grantable: Option<bool>) -> String {
    match grantable {
        Some(true) => format!("GRANT EXECUTE ON FUNCTION {regproc} TO PUBLIC WITH GRANT OPTION;"),
        Some(false) => format!("GRANT EXECUTE ON FUNCTION {regproc} TO PUBLIC;"),
        None => String::new(),
    }
}

async fn check_revoked_privileges(
    admin: &mut PgConnection,
    login_options: sqlx::postgres::PgConnectOptions,
    login: &str,
    role: &str,
    schema: &str,
) -> Result {
    let profile = PgSessionProfile::new(
        login,
        role,
        vec![schema.into()],
        PgSessionTimeouts::disabled(),
    )?
    .with_application_name("priv-check")?;
    let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
        login_options.clone(),
        profile,
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2)),
    )?;
    let test_body = async {
        // Both profiled reset and unprofiled normalize must fall back cleanly
        // to native DISCARD ALL when pg_advisory_unlock_all() EXECUTE is revoked.
        let mut conn = bounded(database.pool().acquire()).await??;
        let initial_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await?;
        let key = 918_273_i64;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&mut *conn)
            .await?;
        drop(conn);
        bounded(async {
            while database.pool().num_idle() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let lock_free: bool = sqlx::query_scalar(
            "SELECT CASE WHEN pg_try_advisory_lock($1) \
             THEN pg_advisory_unlock($1) ELSE false END",
        )
        .bind(key)
        .fetch_one(&mut *admin)
        .await?;
        require!(
            lock_free,
            "DISCARD ALL fallback did not release advisory lock"
        )?;

        // Revoking EXECUTE on has_function_privilege must not prevent idle
        // connection reuse when set_config remains executable.
        let mut reused = bounded(database.pool().acquire()).await??;
        let reused_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *reused)
            .await?;
        require!(
            reused_pid == initial_pid,
            "idle connection reuse failed when has_function_privilege EXECUTE was revoked"
        )?;
        drop(reused);
        bounded(async {
            while database.pool().num_idle() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;

        let plain_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(login_options.clone());
        let tx = batter_sqlx::low_level::PgAtomicTransaction::begin(&plain_pool).await?;
        let _ = tx.rollback().await?;
        plain_pool.close().await;

        check_revoked_kept_statements(admin, login_options, login, role, schema).await?;

        // Revoking EXECUTE on set_config while an application_name-only
        // connection is idle must reject reuse in before_acquire.
        sqlx::raw_sql(
            "REVOKE EXECUTE ON FUNCTION pg_catalog.set_config(text,text,boolean) FROM PUBLIC",
        )
        .execute(&mut *admin)
        .await?;
        let rejected = database.pool().acquire().await;
        require!(
            rejected.is_err(),
            "idle built-in-only checkout succeeded after set_config EXECUTE revocation"
        )?;
        Ok(())
    }
    .await;
    combine(test_body, bounded(database.pool().close()).await)
}

async fn check_revoked_kept_statements(
    admin: &mut PgConnection,
    login_options: sqlx::postgres::PgConnectOptions,
    login: &str,
    role: &str,
    schema: &str,
) -> Result {
    let kept_profile = PgSessionProfile::new(
        login,
        role,
        vec![schema.into()],
        PgSessionTimeouts::disabled(),
    )?
    .with_application_name("priv-kept-check")?
    .with_kept_prepared_statements();
    let kept_database = batter_sqlx::low_level::connect_profiled_pool_lazy(
        login_options,
        kept_profile,
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2)),
    )?;
    let kept_result = async {
        let mut conn = bounded(kept_database.pool().acquire()).await??;
        let kept_key = 918_274_i64;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(kept_key)
            .execute(&mut *conn)
            .await?;
        require!(
            conn.cached_statements_size() > 0,
            "kept checkout should have cached statements before release"
        )?;
        drop(conn);
        bounded(async {
            while kept_database.pool().num_idle() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let lock_free: bool = sqlx::query_scalar(
            "SELECT CASE WHEN pg_try_advisory_lock($1) \
             THEN pg_advisory_unlock($1) ELSE false END",
        )
        .bind(kept_key)
        .fetch_one(&mut *admin)
        .await?;
        require!(
            lock_free,
            "kept-statement DISCARD ALL fallback did not release advisory lock"
        )?;
        let mut after = bounded(kept_database.pool().acquire()).await??;
        require!(
            after.cached_statements_size() == 0,
            "kept-statement 42501 fallback must clear client statement cache"
        )?;
        let server_stmts: i64 =
            sqlx::raw_sql("SELECT count(*) FROM pg_catalog.pg_prepared_statements")
                .fetch_one(&mut *after)
                .await
                .map(|row| sqlx::Row::get(&row, 0))?;
        require!(
            server_stmts == 0,
            "kept-statement 42501 fallback must clear server statements"
        )?;
        Ok(())
    }
    .await;
    combine(kept_result, bounded(kept_database.pool().close()).await)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiles_handle_revoked_advisory_unlock_and_idle_set_config_revocation() -> Result {
    let options = support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let login = format!("priv_login_{suffix}");
    let role = format!("priv_role_{suffix}");
    let schema = format!("priv_schema_{suffix}");
    let unlock_pub =
        public_execute_grant(&mut admin, "pg_catalog.pg_advisory_unlock_all()").await?;
    let set_cfg_pub =
        public_execute_grant(&mut admin, "pg_catalog.set_config(text,text,boolean)").await?;
    let has_fn_pub =
        public_execute_grant(&mut admin, "pg_catalog.has_function_privilege(oid,text)").await?;
    let setup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {login} LOGIN PASSWORD 'priv-regression-password'; \
         CREATE ROLE {role}; CREATE SCHEMA {schema}; \
         GRANT USAGE ON SCHEMA {schema} TO {role}; \
         GRANT {role} TO {login} WITH INHERIT FALSE, SET TRUE; \
         REVOKE EXECUTE ON FUNCTION pg_catalog.pg_advisory_unlock_all() FROM PUBLIC; \
         REVOKE EXECUTE ON FUNCTION pg_catalog.has_function_privilege(oid,text) FROM PUBLIC"
    )))
    .execute(&mut admin)
    .await;
    let body = async {
        setup?;
        let login_options = options
            .username(&login)
            .password("priv-regression-password");
        check_revoked_privileges(&mut admin, login_options, &login, &role, &schema).await
    }
    .await;
    let restore = format!(
        "{} {} {}",
        restore_public_execute("pg_catalog.pg_advisory_unlock_all()", unlock_pub),
        restore_public_execute("pg_catalog.set_config(text,text,boolean)", set_cfg_pub),
        restore_public_execute("pg_catalog.has_function_privilege(oid,text)", has_fn_pub),
    );
    let cleanup = restore_then_cleanup(
        &mut admin,
        &restore,
        &format!(
            "DROP SCHEMA IF EXISTS {schema}; DROP ROLE IF EXISTS {login}; DROP ROLE IF EXISTS {role}"
        ),
    )
    .await;
    let close = bounded(admin.close())
        .await
        .and_then(|result| result.map_err(Into::into));
    combine(body, combine(cleanup, close))
}
