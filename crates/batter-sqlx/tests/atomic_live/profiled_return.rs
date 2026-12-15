use super::{
    fixture, pid,
    profiled_atomic::{assert_retired, wait_for_idle},
    support::{Fixture, Result, bounded, combine},
};
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgProfiledPool, PgScopeError, PgSessionProfile,
    PgSessionTimeouts, PgTransactionError, run_atomic_profiled, run_atomic_profiled_pool,
};
use sqlx::postgres::PgPoolOptions;

pub(super) fn database(fixture: &Fixture, schema: &str) -> Result<PgProfiledPool> {
    let options = fixture.pool.connect_options();
    let login = options.get_username();
    let profile = PgSessionProfile::new(
        login,
        login,
        vec![schema.to_owned()],
        PgSessionTimeouts::disabled(),
    )?
    .with_setting("app.profile", "clean")?;
    Ok(batter_sqlx::low_level::connect_profiled_pool_lazy(
        options.as_ref().clone(),
        profile,
        PgPoolOptions::new().max_connections(1),
    )?)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn only_the_owned_pool_reuses_a_commit_after_reset_even_on_fast_acquire() -> Result {
    let mut fixture = fixture().await?;
    let database = database(&fixture, "public")?;
    let body = async {
        let raw_pid = run_atomic_profiled(&fixture.pool, database.profile(), async |scope| {
            scope.application(async |sql| pid(sql).await).await
        }).await?;
        super::replacement(&fixture.pool, raw_pid).await?;

        let baseline: String = sqlx::query_scalar("SELECT coalesce(current_setting('app.tenant', true), '')")
            .fetch_one(database.pool()).await?;
        let key = fixture.key + 1;
        let original = run_atomic_profiled_pool(&database, async |scope| {
            scope.application(async |sql| {
                sqlx::raw_sql("CREATE TEMP TABLE committed_temp(id integer); SET app.tenant = 'dirty'; SET app.profile = 'dirty'; SET LOCAL app.profile = 'clean'")
                    .execute(sql.executor()).await?;
                sqlx::query("SELECT pg_advisory_lock($1)").bind(key).execute(sql.executor()).await?;
                let dirty: (bool, String, bool) = sqlx::query_as(
                    "SELECT to_regclass('pg_temp.committed_temp') IS NOT NULL, current_setting('app.tenant'),
                    EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND pid=pg_backend_pid())"
                ).fetch_one(sql.executor()).await?;
                assert_eq!(dirty, (true, "dirty".into(), true));
                pid(sql).await
            }).await
        }).await?;
        wait_for_idle(&database).await?;
        // try_acquire skips before_acquire, so only the release hook can establish this state.
        let mut next = database.pool().try_acquire().unwrap();
        let state: (i32, bool, String, String, String, String) = sqlx::query_as(
            "SELECT pg_backend_pid(), to_regclass('pg_temp.committed_temp') IS NULL,
                    current_setting('app.tenant'), current_setting('app.profile'),
                    current_setting('role'), current_schema()::text"
        ).fetch_one(&mut *next).await?;
        let login = fixture.pool.connect_options().get_username().to_owned();
        assert_eq!(state, (original, true, baseline, "clean".into(), login, "public".into()));
        let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key).fetch_one(&mut fixture.observer).await?;
        assert!(free, "skipping DISCARD ALL leaves the session lock held");
        Ok(())
    }.await;
    fixture
        .finish(combine(body, bounded(database.pool().close()).await))
        .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn sql_error_rollback_and_unconfirmed_commit_retire_the_profiled_session() -> Result {
    let fixture = fixture().await?;
    let database = database(&fixture, "public")?;
    let body = async {
        let mut previous = None;
        let error = run_atomic_profiled_pool(&database, async |scope| {
            scope.application(async |sql| {
                previous = Some(pid(sql).await?);
                sqlx::query("SELECT 1 / 0").execute(sql.executor()).await
            }).await
        }).await.unwrap_err();
        assert!(matches!(error, PgAtomicError::Rejected(PgScopeError::Application(ref cause))
            if cause.as_database_error().unwrap().code().as_deref() == Some("22012")));
        assert_retired(&database, previous.take().unwrap()).await?;

        let error = run_atomic_profiled_pool(&database, async |scope| {
            previous = Some(scope.application(async |sql| pid(sql).await).await?);
            Err::<(), _>(PgScopeError::Application(sqlx::Error::RowNotFound))
        }).await.unwrap_err();
        assert!(matches!(error, PgAtomicError::Rejected(PgScopeError::Application(sqlx::Error::RowNotFound))));
        assert_retired(&database, previous.take().unwrap()).await?;

        let error = run_atomic_profiled_pool(&database, async |scope| {
            scope.application(async |sql| {
                sqlx::raw_sql("CREATE TEMP TABLE deferred_commit(id int UNIQUE DEFERRABLE INITIALLY DEFERRED);
                               INSERT INTO deferred_commit VALUES (1), (1)").execute(sql.executor()).await?;
                pid(sql).await
            }).await
        }).await.unwrap_err();
        let PgAtomicError::Uncertain(PgAtomicUncertainty::CommitUnconfirmed {
            output, cause: PgTransactionError::Query(cause),
        }) = error else { panic!("expected an unconfirmed COMMIT: {error:?}") };
        assert_eq!(cause.native().as_database_error().unwrap().code().as_deref(), Some("23505"));
        assert_retired(&database, output).await
    }.await;
    fixture
        .finish(combine(body, bounded(database.pool().close()).await))
        .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn cancellation_and_unwind_after_work_retire_the_profiled_session() -> Result {
    let fixture = fixture().await?;
    let database = database(&fixture, "public")?;
    let body = async {
        for unwind in [false, true] {
            let pool = database.clone();
            let (send, receive) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                run_atomic_profiled_pool(&pool, async move |scope| {
                    let previous = scope.application(async |sql| pid(sql).await).await?;
                    send.send(previous).unwrap();
                    assert!(!unwind, "unwind before commit");
                    std::future::pending::<std::result::Result<(), PgScopeError<sqlx::Error>>>()
                        .await
                })
                .await
            });
            let previous = bounded(receive).await??;
            if !unwind {
                task.abort();
            }
            let failure = bounded(task).await?.unwrap_err();
            assert_eq!(failure.is_panic(), unwind);
            assert_eq!(failure.is_cancelled(), !unwind);
            assert_retired(&database, previous).await?;
        }
        Ok(())
    }
    .await;
    fixture
        .finish(combine(body, bounded(database.pool().close()).await))
        .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn failed_release_verification_closes_without_reclassifying_commit() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!("commit_profile_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&mut fixture.observer)
        .await?;
    let database = database(&fixture, &schema)?;
    let body = async {
        let committed = run_atomic_profiled_pool(&database, async |scope| {
            let previous = scope.application(async |sql| pid(sql).await).await?;
            // Lose schema USAGE after the last in-transaction validation.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
                .execute(&mut fixture.observer)
                .await
                .map_err(PgScopeError::Application)?;
            Ok::<_, PgScopeError<sqlx::Error>>(previous)
        })
        .await?;
        bounded(async {
            while database.pool().size() != 0 {
                assert!(
                    database.pool().try_acquire().is_none(),
                    "failed verification published an idle connection"
                );
                tokio::task::yield_now().await;
            }
        })
        .await?;
        super::support::observe(
            "failed release left the committed backend open",
            async || {
                let ended: bool = sqlx::query_scalar(
                    "SELECT NOT EXISTS (SELECT FROM pg_stat_activity WHERE pid = $1)",
                )
                .bind(committed)
                .fetch_one(&mut fixture.observer)
                .await?;
                Ok(ended.then_some(()))
            },
        )
        .await
    }
    .await;
    fixture
        .finish(combine(body, bounded(database.pool().close()).await))
        .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn release_exceeding_the_pool_budget_discards_the_checkout() -> Result {
    let fixture = fixture().await?;
    let database = database(&fixture, "public")?;
    let body = async {
        let committed = run_atomic_profiled_pool(&database, async |scope| {
            scope.application(async |sql| pid(sql).await).await
        })
        .await?;
        // On this single-thread runtime the release task cannot poll until we
        // yield. Expire the entire cleanup budget before its first round trip.
        tokio::time::pause();
        tokio::time::advance(
            database.pool().options().get_acquire_timeout() + std::time::Duration::from_secs(1),
        )
        .await;
        tokio::time::resume();
        assert_retired(&database, committed).await
    }
    .await;
    fixture
        .finish(combine(body, bounded(database.pool().close()).await))
        .await
}
