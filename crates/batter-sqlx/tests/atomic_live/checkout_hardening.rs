use super::{
    fixture,
    profiled_atomic::wait_for_idle,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{
    FailureClass, PgProfiledPool, PgReadOnlySnapshot, PgSessionProfile, PgSessionTimeouts,
    PgSnapshotError, PgTransactionError, low_level::PgAtomicTransaction,
};
use sqlx::{
    Connection, PgConnection,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::time::Duration;

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn assert_explicit_profile_error_classification(
    login_options: PgConnectOptions,
    login: &str,
    trusted: &str,
) -> Result {
    // Explicit-profile runners must preserve direct native database error
    // classification without double-wrapping SqlxFailure.
    let missing_role = PgSessionProfile::new(
        login,
        "missing_role_for_classification_test",
        vec![trusted.into()],
        PgSessionTimeouts::disabled(),
    )?;
    let plain_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(login_options);
    let atomic_err = PgAtomicTransaction::begin_profiled(&plain_pool, &missing_role)
        .await
        .unwrap_err();
    let PgTransactionError::Query(failure) = atomic_err else {
        panic!("expected Query error from begin_profiled, got {atomic_err:?}");
    };
    require!(
        failure.class() == FailureClass::Database
            && failure
                .native()
                .as_database_error()
                .and_then(|e| e.code())
                .as_deref()
                == Some("22023"),
        "begin_profiled lost native Database FailureClass/SQLSTATE"
    )?;

    let snapshot_err =
        PgReadOnlySnapshot::inspect_profiled(&plain_pool, &missing_role, async |_| {
            Ok::<(), std::io::Error>(())
        })
        .await
        .unwrap_err();
    let PgSnapshotError::Transaction(PgTransactionError::Query(failure)) = snapshot_err else {
        panic!("expected Transaction(Query) from inspect_profiled, got {snapshot_err:?}");
    };
    require!(
        failure.class() == FailureClass::Database
            && failure
                .native()
                .as_database_error()
                .and_then(|e| e.code())
                .as_deref()
                == Some("22023"),
        "inspect_profiled lost native Database FailureClass/SQLSTATE"
    )?;
    plain_pool.close().await;
    Ok(())
}

async fn exercise_hardened_reset(
    database: &PgProfiledPool,
    observer: &mut PgConnection,
    admin_options: &PgConnectOptions,
    role: &str,
    key: i64,
) -> Result {
    // Hold a concurrent read-write transaction with an XID so GetSafeSnapshot()
    // would block/deadlock if RESET_STATEMENTS ran in an implicit serializable
    // read-only deferrable transaction.
    let mut writer = bounded(PgConnection::connect_with(admin_options)).await??;
    let body = async {
        sqlx::raw_sql("BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT pg_catalog.pg_current_xact_id()")
            .execute(&mut writer)
            .await?;
        let mut conn = bounded(database.pool().acquire()).await??;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SELECT pg_advisory_lock({key}); \
             SET default_transaction_isolation = 'serializable'; \
             SET default_transaction_read_only = on; \
             SET default_transaction_deferrable = on; \
             SET transaction_timeout = '50ms'; \
             SET client_encoding = 'LATIN1'; \
             SET standard_conforming_strings = off; \
             SET backslash_quote = off"
        )))
        .execute(&mut *conn)
        .await?;
        drop(conn);
        wait_for_idle(database).await?;

        let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
        let (reused_pid, effective, encoding): (i32, String, String) = database
            .run_atomic_in(&context, "harden.verify", async |scope| {
                scope
                    .application(async |sql| {
                        sqlx::query_as(
                            "SELECT pg_backend_pid(), current_user::text, \
                             current_setting('client_encoding')",
                        )
                        .fetch_one(sql.executor())
                        .await
                    })
                    .await
            })
            .await?;
        require!(
            reused_pid == pid && effective == role && encoding == "UTF8",
            "dirty encoding/serializable/timeout checkout did not reset cleanly on reuse"
        )?;
        let lock_free: bool = sqlx::query_scalar(
            "SELECT CASE WHEN pg_try_advisory_lock($1) \
             THEN pg_advisory_unlock($1) ELSE false END",
        )
        .bind(key)
        .fetch_one(observer)
        .await?;
        require!(lock_free, "advisory lock survived hardened reset")
    }
    .await;
    let _ = sqlx::raw_sql("ROLLBACK").execute(&mut writer).await;
    let close_writer = bounded(writer.close())
        .await
        .and_then(|r| r.map_err(Into::into));
    combine(body, close_writer)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_reset_survives_serializable_deferrable_timeout_and_operator_hijack() -> Result {
    let mut fixture = fixture().await?;
    let options: PgConnectOptions = super::support::live_url(
        "BATTER_SQLX_ADMIN_URL",
        "live checks require BATTER_SQLX_ADMIN_URL",
    )?
    .parse()?;
    let mut admin = bounded(PgConnection::connect_with(&options)).await??;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let login = format!("harden_login_{suffix}");
    let role = format!("harden_rôle_{suffix}");
    let trusted = format!("harden_schéma_{suffix}");
    let poison = format!("harden_poison_{suffix}");
    let q_role = quote_ident(&role);
    let q_trusted = quote_ident(&trusted);

    let setup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {login} LOGIN PASSWORD 'harden-test-password'; \
         CREATE ROLE {q_role}; \
         GRANT {q_role} TO {login} WITH INHERIT FALSE, SET TRUE; \
         CREATE SCHEMA {q_trusted}; CREATE SCHEMA {poison}; \
         GRANT USAGE ON SCHEMA {q_trusted}, {poison} TO {q_role}; \
         CREATE FUNCTION {poison}.hijack_mul(numeric, integer) RETURNS numeric \
         LANGUAGE SQL AS 'SELECT 999999::numeric'; \
         CREATE OPERATOR {poison}.* (LEFTARG = numeric, RIGHTARG = integer, \
         PROCEDURE = {poison}.hijack_mul); \
         CREATE FUNCTION {poison}.hijack_mul_nn(numeric, numeric) RETURNS numeric \
         LANGUAGE SQL AS 'SELECT 888888::numeric'; \
         CREATE OPERATOR {poison}.* (LEFTARG = numeric, RIGHTARG = numeric, \
         PROCEDURE = {poison}.hijack_mul_nn); \
         ALTER ROLE {login} SET search_path = {poison}, pg_catalog; \
         ALTER ROLE {login} SET transaction_timeout = '15s'"
    )))
    .execute(&mut admin)
    .await;

    let body = async {
        setup?;
        let login_options = options
            .clone()
            .username(&login)
            .password("harden-test-password");
        let s = Duration::from_secs;
        let profile = PgSessionProfile::new(
            &login,
            &role,
            vec![trusted.clone()],
            PgSessionTimeouts::new(s(7), s(2), s(5), s(11))?,
        )?
        .with_application_name("harden-app")?;
        let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
            login_options.clone(),
            profile,
            PgPoolOptions::new().max_connections(1),
        )?;
        let check = async {
            exercise_hardened_reset(
                &database,
                &mut fixture.observer,
                &options,
                &role,
                fixture.key + 777,
            )
            .await?;
            assert_explicit_profile_error_classification(login_options, &login, &trusted).await
        }
        .await;
        combine(check, bounded(database.pool().close()).await)
    }
    .await;

    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {q_trusted}, {poison} CASCADE; \
         DROP ROLE IF EXISTS {login}, {q_role}"
    )))
    .execute(&mut admin)
    .await
    .map(|_| ())
    .map_err(Into::into);
    let close = bounded(admin.close())
        .await
        .and_then(|r| r.map_err(Into::into));
    fixture.finish(combine(body, combine(cleanup, close))).await
}
