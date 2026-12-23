use super::{
    fixture, pid,
    profiled_atomic::{assert_retired, wait_for_idle},
    profiled_return::database,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::{OperationError, OperationOwner};
use batter_sqlx::{PgAtomicError, PgAtomicUncertainty, PgScopeError};
use std::time::Duration;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn one_scope_transaction_commits_or_acknowledges_its_rollback() -> Result {
    let mut fixture = fixture().await?;
    let database = database(&fixture, "public")?;
    let table = format!("public.one_scope_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table} (id int)"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let insert = |id: i32| format!("INSERT INTO {table} VALUES ({id})");
    let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
    let body = async {
        let committed = database
            .run_atomic_sql_in(&context, "one.commit.cold", async |sql| {
                sqlx::raw_sql(sqlx::AssertSqlSafe(insert(1)))
                    .execute(sql.executor())
                    .await?;
                pid(sql).await
            })
            .await?;
        wait_for_idle(&database).await?;
        assert_eq!(database.pool().num_idle(), 1);

        let reused = database
            .run_atomic_sql_in(&context, "one.commit.idle", async |sql| {
                sqlx::raw_sql(sqlx::AssertSqlSafe(insert(2)))
                    .execute(sql.executor())
                    .await?;
                pid(sql).await
            })
            .await?;
        assert_eq!(reused, committed);
        wait_for_idle(&database).await?;
        assert_eq!(database.pool().num_idle(), 1);

        let mut rejected = None;
        let error = database
            .run_atomic_sql_in(&context, "one.reject.idle", async |sql| {
                rejected = Some(pid(sql).await?);
                sqlx::raw_sql(sqlx::AssertSqlSafe(insert(3)))
                    .execute(sql.executor())
                    .await?;
                sqlx::raw_sql("SET app.profile = 'dirty'; SET LOCAL app.profile = 'local'")
                    .execute(sql.executor())
                    .await?;
                Err::<(), _>(sqlx::Error::RowNotFound)
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            OperationError::Failed(PgAtomicError::Rejected(PgScopeError::Application(
                sqlx::Error::RowNotFound
            )))
        ));
        assert_eq!(rejected, Some(committed));
        assert_retired(&database, committed).await?;
        wait_for_idle(&database).await?;
        assert_eq!(database.pool().num_idle(), 1);

        let error = database
            .run_atomic_sql_in(&context, "one.escape", async |sql| {
                sqlx::raw_sql(sqlx::AssertSqlSafe(insert(4)))
                    .execute(sql.executor())
                    .await?;
                sqlx::raw_sql("ROLLBACK").execute(sql.executor()).await?;
                Ok::<_, sqlx::Error>(())
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            OperationError::Failed(PgAtomicError::Uncertain(
                PgAtomicUncertainty::ScopeLost { .. }
            ))
        ));

        let kept: Vec<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM {table} ORDER BY id"
        )))
        .fetch_all(&mut fixture.observer)
        .await?;
        assert_eq!(kept, [1, 2]);
        Ok(())
    }
    .await;
    let dropped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&mut fixture.observer)
        .await
        .map(|_| ())
        .map_err(Into::into);
    let closed = bounded(database.pool().close()).await;
    fixture
        .finish(combine(body, combine(dropped, closed)))
        .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn one_scope_transaction_replaces_a_dead_idle_backend() -> Result {
    let mut fixture = fixture().await?;
    let database = database(&fixture, "public")?;
    let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
    let body = async {
        let read = async || {
            database
                .run_atomic_sql_in(&context, "one.read", async |sql| pid(sql).await)
                .await
        };
        let original = read().await?;
        wait_for_idle(&database).await?;
        let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
            .bind(original)
            .fetch_one(&mut fixture.observer)
            .await?;
        require!(terminated, "the idle backend must exit")?;
        assert_eq!(database.pool().num_idle(), 1, "the pool still offers it");
        assert_ne!(read().await?, original);
        Ok(())
    }
    .await;
    let closed = bounded(database.pool().close()).await;
    fixture.finish(combine(body, closed)).await
}
