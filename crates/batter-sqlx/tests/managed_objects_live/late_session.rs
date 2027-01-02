use super::{Fixture, PublicExecute, Role, changed, late};
use crate::support::{Result, require};
use sqlx::AssertSqlSafe;
use std::time::Duration;

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_upgrade_retries_after_lock_timeout_and_keeps_grants() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema().to_owned();
        let timed = fixture
            .pool_with(Role::Migrator, &[("lock_timeout", "150ms")])
            .await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let mut writer = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {s}.records(note) VALUES ('held')"
        )))
        .execute(&mut *writer)
        .await?;
        let apply = late(fixture, &timed, &next, async |sql| {
            sqlx::query(AssertSqlSafe(format!(
                "GRANT EXECUTE ON FUNCTION {s}.stamp() TO {}",
                fixture.delegate()
            )))
            .execute(sql.executor())
            .await?;
            Ok(())
        });
        let release = async {
            tokio::time::sleep(Duration::from_millis(800)).await;
            writer.commit().await
        };
        let (applied, released) = tokio::join!(apply, release);
        released?;
        let granted: bool = sqlx::query_scalar("SELECT has_function_privilege($1,$2,'EXECUTE')")
            .bind(fixture.delegate())
            .bind(format!("{s}.stamp()"))
            .fetch_one(&pool)
            .await?;
        require!(
            applied.is_ok_and(|applied| applied.created_or_replaced() == 2) && granted,
            "upgrade must outlast lock_timeout and commit the grant"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_restores_the_session_role_after_grants() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema().to_owned();
        let (delegate, migrator) = (fixture.delegate().to_owned(), fixture.migrator().to_owned());
        fixture
            .admin(&format!("GRANT {delegate} TO {migrator}"))
            .await?;
        let mut inside = None;
        let applied = late(fixture, &pool, &next, async |sql| {
            sqlx::raw_sql(AssertSqlSafe(format!(
                "GRANT EXECUTE ON FUNCTION {s}.stamp() TO {delegate}; SET LOCAL ROLE {delegate}"
            )))
            .execute(sql.executor())
            .await?;
            inside = Some(
                sqlx::query_scalar::<_, String>("SELECT current_user::text")
                    .fetch_one(sql.executor())
                    .await?,
            );
            Ok(())
        })
        .await;
        require!(
            inside.as_deref() == Some(delegate.as_str()),
            "callback did not switch role"
        )?;
        require!(
            applied.is_ok_and(|applied| applied.created_or_replaced() == 2)
                && fixture.trigger_exists(&pool, "records_touch").await?,
            "managed DDL after grants must run as the session role"
        )
    })
    .await
}
