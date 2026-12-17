use super::{
    fixture,
    support::{Result, bounded, require},
};
use batter_sqlx::{
    PgAtomicScope, PgSessionProfile, PgSessionTimeouts, run_atomic_in, run_atomic_profiled_in,
};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn owned_pool_replaces_hooks_and_restores_fast_acquisition_and_atomic_policy() -> Result {
    let mut fixture = fixture().await?;
    let body = async {
        let options = fixture.pool.connect_options().as_ref().clone().application_name("startup");
        let login = options.get_username().to_owned();
        let timeouts = PgSessionTimeouts::new(
            Duration::from_secs(2),
            Duration::from_millis(250),
            Duration::ZERO,
            Duration::ZERO,
        )?;
        let profile = PgSessionProfile::for_connect_options(&options, &login, vec!["public".into()], timeouts)?
            .with_application_name("profiled")?
            .with_setting("app.tenant", "expected")?;
        let mut cleanup = batter_core::cleanup::CleanupStack::new();
        let database = batter_sqlx::pool_in(cleanup.reserve("pool")?,
            PgPoolOptions::new().max_connections(1)
                .after_connect(|_, _| Box::pin(async { panic!("replaced connect hook") }))
                .before_acquire(|_, _| Box::pin(async { panic!("replaced acquire hook") }))
                .after_release(|_, _| Box::pin(async { panic!("replaced release hook") })),
            options, profile)?;
        let mut connection = bounded(database.pool().acquire()).await??;
        let original: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *connection).await?;
        let key = fixture.key + 1;
        for fast in [false, true] {
            sqlx::raw_sql("CREATE TEMP TABLE profile_pool_temp(id integer); \
                SET app.tenant = 'contaminated'; SET search_path = pg_catalog")
                .execute(&mut *connection).await?;
            let present: bool = sqlx::query_scalar(
                "SELECT to_regclass('pg_temp.profile_pool_temp') IS NOT NULL")
                .fetch_one(&mut *connection).await?;
            require!(present, "contamination must create the temporary table")?;
            sqlx::query("SELECT pg_advisory_lock($1)").bind(key)
                .execute(&mut *connection).await?;
            let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(key).fetch_one(&mut fixture.observer).await?;
            require!(!available, "the checked-out session must hold the lock")?;
            drop(connection);
            connection = if fast {
                bounded(async {
                    loop {
                        if let Some(connection) = database.pool().try_acquire() {
                            break connection;
                        }
                        tokio::task::yield_now().await;
                    }
                }).await?
            } else {
                bounded(database.pool().acquire()).await??
            };
            let reused: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *connection).await?;
            require!(reused == original, "cleanup must reuse the same physical session")?;
            let present: bool = sqlx::query_scalar(
                "SELECT to_regclass('pg_temp.profile_pool_temp') IS NOT NULL")
                .fetch_one(&mut *connection).await?;
            require!(!present, "release must remove the temporary table")?;
            let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(key).fetch_one(&mut fixture.observer).await?;
            require!(available, "release must clear the session advisory lock")?;
            sqlx::query("SELECT pg_advisory_unlock($1)").bind(key)
                .execute(&mut fixture.observer).await?;
            let observed: (String, String) = sqlx::query_as(
                "SELECT current_schema()::text, current_setting('app.tenant')")
                .fetch_one(&mut *connection).await?;
            assert_eq!(observed, ("public".into(), "expected".into()));
        }
        drop(connection);
        let context = batter_core::operation::OperationOwner::new(Duration::from_secs(5))?.into_context();
        let observed = run_atomic_profiled_in(&database, &context, "test.profiled", async |scope| {
            scope.application(async |sql| {
                sqlx::query_as::<_, (String, String, String)>(
                    "SELECT current_user::text, current_schema()::text, current_setting('app.tenant')")
                    .fetch_one(sql.executor()).await
            }).await
        }).await?;
        assert_eq!(observed, (login, "public".into(), "expected".into()));
        let name = async |scope: &mut PgAtomicScope| {
            scope.application(async |sql| {
                sqlx::query_scalar::<_, String>("SHOW application_name")
                    .fetch_one(sql.executor()).await
            }).await
        };
        assert_eq!(database.run_atomic_in(&context, "test.method", name).await?, "profiled");
        assert_eq!(run_atomic_in(database.pool(), &context, "test.raw", name).await?, "startup");
        let checkout: String = bounded(sqlx::query_scalar("SHOW application_name")
            .fetch_one(database.pool())).await??;
        assert_eq!(checkout, "profiled");
        let budget = batter_core::cleanup::CleanupBudget::new(
            Duration::from_secs(3), Duration::from_secs(3), Duration::from_secs(1))?;
        assert!(cleanup.close(budget).await.is_success());
        assert!(database.pool().is_closed());
        Ok(())
    }.await;
    fixture.finish(body).await
}
