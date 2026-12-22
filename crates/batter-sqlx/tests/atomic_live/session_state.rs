use super::*;
use batter_sqlx::PgReadOnlySnapshot;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn atomic_and_snapshot_completion_retire_session_state() -> Result {
    let mut fixture = fixture().await?;
    let key = fixture.key + 1;
    let body = async {
        for mode in 0..3 {
            let previous = if mode == 2 {
                PgReadOnlySnapshot::inspect(&fixture.pool, async |sql| {
                    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(sql.executor()).await?;
                    sqlx::query("SELECT pg_advisory_lock($1)").bind(key).execute(sql.executor()).await?;
                    Ok::<_, sqlx::Error>(pid)
                }).await?
            } else {
                let (tx, previous) = transaction(&fixture.pool).await?;
                let (tx, ()) = tx.application(async |sql| {
                    sqlx::raw_sql("SET search_path = hidden_application_schema; SET statement_timeout = '7s'")
                        .execute(sql.executor()).await?;
                    sqlx::query("SELECT pg_advisory_lock($1)").bind(key).execute(sql.executor()).await?;
                    Ok::<_, sqlx::Error>(())
                }).await?;
                if mode == 0 { let _ = tx.commit().await?; }
                else { let _ = tx.rollback().await?; }
                previous
            };
            replacement(&fixture.pool, previous).await?;
            let (path, timeout): (String, String) = sqlx::query_as("SELECT current_setting('search_path'), current_setting('statement_timeout')")
                .fetch_one(&fixture.pool).await?;
            assert!(!path.contains("hidden_application_schema"));
            assert_eq!(timeout, "0");
            tokio::time::timeout(support::OBSERVE, async {
                loop {
                    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                        .bind(key).fetch_one(&mut fixture.observer).await?;
                    if acquired { break Ok::<_, sqlx::Error>(()); }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }).await??;
            sqlx::query("SELECT pg_advisory_unlock($1)").bind(key).execute(&mut fixture.observer).await?;
        }
        Ok(())
    }.await;
    fixture.finish(body).await
}

async fn assert_retiring_raw_runners_discard_plans(
    pool: &sqlx::PgPool,
    profile: &batter_sqlx::PgSessionProfile,
    routine: &str,
) -> Result {
    let call = format!("SELECT pg_backend_pid(), {routine}()");
    for kind in 0..3 {
        let poisoned_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(pool)
            .await?;
        sqlx::raw_sql("SET DateStyle = 'ISO, DMY'")
            .execute(pool)
            .await?;
        let dmy: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {routine}()")))
            .fetch_one(pool)
            .await?;
        assert_eq!(dmy, "2026-02-01");
        let (seen_pid, parsed) = match kind {
            0 => {
                let tx = PgAtomicTransaction::begin_profiled(pool, profile).await?;
                let (tx, pair) = tx
                    .application(async |sql| {
                        sqlx::query_as::<_, (i32, String)>(sqlx::AssertSqlSafe(call.clone()))
                            .fetch_one(sql.executor())
                            .await
                    })
                    .await?;
                let _ = tx.rollback().await?;
                pair
            }
            1 => {
                PgReadOnlySnapshot::inspect(pool, async |sql| {
                    sqlx::query_as::<_, (i32, String)>(sqlx::AssertSqlSafe(call.clone()))
                        .fetch_one(sql.executor())
                        .await
                })
                .await?
            }
            _ => {
                PgReadOnlySnapshot::inspect_profiled(pool, profile, async |sql| {
                    sqlx::query_as::<_, (i32, String)>(sqlx::AssertSqlSafe(call.clone()))
                        .fetch_one(sql.executor())
                        .await
                })
                .await?
            }
        };
        assert_eq!(seen_pid, poisoned_pid, "must reuse poisoned raw backend");
        assert_eq!(
            parsed, "2026-01-02",
            "retiring raw-pool runner ({kind}) must discard inherited routine plans"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn acquisition_resets_inherited_state_and_statement_cache() -> Result {
    use batter_sqlx::{PgSessionProfile, PgSessionTimeouts};
    let mut fixture = fixture().await?;
    let key = fixture.key + 1;
    let routine = format!("public.raw_pool_date_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {routine}() RETURNS text LANGUAGE plpgsql AS \
         'BEGIN RETURN (''01/02/2026''::date)::text; END'"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let login = fixture.pool.connect_options().get_username().to_owned();
    let profile = PgSessionProfile::new(
        &login,
        &login,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )?;
    let body = async {
        let previous: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&fixture.pool)
            .await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SET search_path = inherited_shadow; \
             CREATE TEMP TABLE inherited_temp(id integer); \
             SET DateStyle = 'ISO, DMY'; \
             SELECT {routine}()"
        )))
        .execute(&fixture.pool)
        .await?;
        let dmy: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {routine}()")))
            .fetch_one(&fixture.pool)
            .await?;
        assert_eq!(dmy, "2026-02-01", "raw pool cached DMY routine plan");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&fixture.pool)
            .await?;
        let tx = PgAtomicTransaction::begin(&fixture.pool).await?;
        let (tx, ()) = tx
            .application(async |sql| {
                assert_eq!(
                    pid(sql).await?,
                    previous,
                    "reset checks the inherited physical session"
                );
                let (path, temp, parsed): (String, Option<String>, String) =
                    sqlx::query_as(sqlx::AssertSqlSafe(format!(
                        "SELECT current_setting('search_path'), \
                                to_regclass('pg_temp.inherited_temp')::text, \
                                {routine}()"
                    )))
                    .fetch_one(sql.executor())
                    .await?;
                assert!(!path.contains("inherited_shadow"));
                assert_eq!(temp, None);
                assert_eq!(
                    parsed, "2026-01-02",
                    "raw begin must discard inherited DateStyle plan"
                );
                Ok::<_, sqlx::Error>(())
            })
            .await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut fixture.observer)
            .await?;
        assert!(acquired, "begin must release inherited session locks");
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(key)
            .execute(&mut fixture.observer)
            .await?;
        let _ = tx.rollback().await?;
        assert_retiring_raw_runners_discard_plans(&fixture.pool, &profile, &routine).await
    }
    .await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP FUNCTION IF EXISTS {routine}()"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn failed_session_normalization_retires_instead_of_returning() -> Result {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let fixture = fixture().await?;
    let body = async {
        let terminate = Arc::new(AtomicBool::new(false));
        let hook = terminate.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .before_acquire(move |connection, _| {
                let terminate = hook.swap(false, Ordering::SeqCst);
                Box::pin(async move {
                    if terminate {
                        sqlx::query("SELECT pg_terminate_backend(pg_backend_pid())")
                            .execute(connection)
                            .await
                            .expect_err("terminate this backend");
                    }
                    Ok(true)
                })
            })
            .connect_with((*fixture.pool.connect_options()).clone())
            .await?;
        let previous: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&pool)
            .await?;
        terminate.store(true, Ordering::SeqCst);
        assert!(PgAtomicTransaction::begin(&pool).await.is_err());
        replacement(&pool, previous).await?;
        support::bounded(pool.close()).await?;
        Ok(())
    }
    .await;
    fixture.finish(body).await
}
