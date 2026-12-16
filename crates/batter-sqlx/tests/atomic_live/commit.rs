use super::*;
use sqlx::Connection;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn commit_in_flight_cancellation_and_disconnect_are_uncertain() -> Result {
    for profiled in [true, false] {
        for cancel in [true, false] {
            let mut fixture = fixture().await?;
            let table = format!("batter_commit_{}", fixture.key);
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE TABLE {table}(id integer UNIQUE DEFERRABLE INITIALLY DEFERRED)"
            )))
            .execute(&mut fixture.observer)
            .await?;
            let url = support::live_url("DATABASE_URL", "live checks require DATABASE_URL")?;
            let mut blocker = sqlx::PgConnection::connect(&url).await?;
            let mut blocking = blocker.begin().await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} VALUES (1)"
            )))
            .execute(&mut *blocking)
            .await?;
            let database = super::profiled_return::database(&fixture, "public")?;
            let body = async {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                let insert = sqlx::AssertSqlSafe(format!("INSERT INTO {table} VALUES (1)"));
                let work = async move |sql: &mut PgScopedSql<'_>| {
                    let previous = pid(sql).await?;
                    sqlx::raw_sql(insert).execute(sql.executor()).await?;
                    sender.send(previous).unwrap();
                    Ok::<_, sqlx::Error>(())
                };
                let task = if profiled {
                    let pool = database.clone();
                    tokio::spawn(async move {
                        let result =
                            batter_sqlx::run_atomic_profiled_pool(&pool, async move |scope| {
                                scope.application(work).await
                            })
                            .await;
                        assert!(
                            matches!(
                                result,
                                Err(batter_sqlx::PgAtomicError::Uncertain(
                                    batter_sqlx::PgAtomicUncertainty::CommitUnconfirmed { .. }
                                ))
                            ),
                            "lost commit acknowledgement: {result:?}"
                        );
                    })
                } else {
                    let tx = PgAtomicTransaction::begin(&fixture.pool).await?;
                    let (tx, ()) = tx.application(work).await?;
                    tokio::spawn(async move {
                        tx.commit().await.unwrap_err();
                    })
                };
                let previous = support::bounded(receiver).await??;
                assert_committing(&mut fixture, previous).await?;
                if cancel {
                    fixture.retired.push(previous);
                    task.abort();
                    assert!(support::bounded(task).await?.unwrap_err().is_cancelled());
                } else {
                    sqlx::query("SELECT pg_terminate_backend($1)")
                        .bind(previous)
                        .execute(&mut fixture.observer)
                        .await?;
                    support::bounded(task).await??;
                }
                if profiled {
                    super::profiled_atomic::assert_retired(&database, previous).await?;
                } else if cancel {
                    fixture.replacement_and_close().await?;
                } else {
                    replacement(&fixture.pool, previous).await?;
                }
                Ok(())
            }
            .await;
            blocking.rollback().await?;
            blocker.close().await?;
            support::bounded(
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
                    .execute(&mut fixture.observer),
            )
            .await??;
            fixture
                .finish(support::combine(
                    body,
                    support::bounded(database.pool().close()).await,
                ))
                .await?;
        }
    }
    Ok(())
}

async fn assert_committing(fixture: &mut support::Fixture, previous: i32) -> Result {
    fixture.blocked(previous).await?;
    let query: String = sqlx::query_scalar("SELECT query FROM pg_stat_activity WHERE pid=$1")
        .bind(previous)
        .fetch_one(&mut fixture.observer)
        .await?;
    assert_eq!(
        query, "COMMIT",
        "fault must occur during COMMIT, not validation"
    );
    Ok(())
}
