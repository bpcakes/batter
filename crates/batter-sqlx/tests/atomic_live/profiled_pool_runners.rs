use super::{
    fixture,
    policy::{Failure, Policy},
    profiled_atomic::{
        Expected, assert_breakdown, assert_retired, assert_reused, record_queries, wait_for_idle,
    },
    support::{Result, bounded, combine},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgProfileError, PgProfiledPool, PgScopeError,
    PgScopeFailure, PgScopeLoss, PgSessionProfile, PgSessionTimeouts, PgTransactionError,
    run_atomic_profiled_pool, run_atomic_profiled_pool_fail_fast_with,
    run_atomic_profiled_pool_with,
};
use sqlx::postgres::PgPoolOptions;
use std::{sync::Arc, time::Duration};

async fn check_fresh(database: &PgProfiledPool) -> Result {
    let fresh_total = 7;
    let (result, queries) = record_queries(run_atomic_profiled_pool(database, async |scope| {
        scope
            .application(async |sql| {
                sqlx::query_as::<_, (i32, Option<String>)>(
                    "SELECT pg_backend_pid(), pg_catalog.pg_current_xact_id_if_assigned()::text",
                )
                .fetch_one(sql.executor())
                .await
            })
            .await
    }))
    .await;
    let (pid, xid) = result?;
    assert!(xid.is_some());
    assert_breakdown(
        "fresh run_atomic_profiled_pool",
        &queries,
        Expected {
            total: fresh_total,
            resets: 1,
            applies: 1,
            revalidates: 0,
            validations: 3,
            releases: 1,
        },
    );
    assert_reused(database, pid).await?;

    let (result, queries) = record_queries(run_atomic_profiled_pool_with(
        database,
        &Policy,
        async |mut scope| {
            scope
                .sql(async |sql| {
                    Ok(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")
                        .fetch_one(sql.executor())
                        .await?)
                })
                .await
        },
    ))
    .await;
    assert_eq!(result?, 42);
    assert_breakdown(
        "fresh run_atomic_profiled_pool_with",
        &queries,
        Expected {
            total: fresh_total,
            resets: 1,
            applies: 1,
            revalidates: 0,
            validations: 3,
            releases: 1,
        },
    );
    wait_for_idle(database).await?;
    drop(database.pool().try_acquire().unwrap().detach());

    let (result, queries) = record_queries(run_atomic_profiled_pool_fail_fast_with(
        database,
        &Policy,
        async |mut scope| {
            scope
                .sql(async |sql| {
                    Ok(sqlx::query_scalar::<_, i64>("SELECT 43::bigint")
                        .fetch_one(sql.executor())
                        .await?)
                })
                .await
        },
    ))
    .await;
    assert_eq!(result?, 43);
    assert_breakdown(
        "fresh run_atomic_profiled_pool_fail_fast_with",
        &queries,
        Expected {
            total: fresh_total,
            resets: 1,
            applies: 1,
            revalidates: 0,
            validations: 3,
            releases: 0,
        },
    );
    wait_for_idle(database).await?;
    drop(database.pool().try_acquire().unwrap().detach());
    Ok(())
}

async fn check_methods(database: &PgProfiledPool, kind: ProfileKind) -> Result {
    let context = OperationOwner::new(Duration::from_secs(5))?.into_context();
    let (result, queries) = record_queries(database.run_atomic(async |scope| {
        scope
            .application(async |sql| {
                sqlx::query_as::<_, (i32, String, Option<String>)>(
                    "SELECT pg_backend_pid(), current_setting('application_name'), current_setting('app.tenant', true)",
                )
                .fetch_one(sql.executor())
                .await
            })
            .await
    }))
    .await;
    let (pid, app_name, tenant) = result?;
    if kind == ProfileKind::WithSetting {
        assert_eq!(app_name, "profiled-pool-runners");
        assert_eq!(tenant.as_deref(), Some("expected"));
    }
    assert_breakdown(
        "fresh PgProfiledPool::run_atomic",
        &queries,
        Expected {
            total: 7,
            resets: 1,
            applies: 1,
            revalidates: 0,
            validations: 3,
            releases: 1,
        },
    );
    wait_for_idle(database).await?;

    let (result, queries) =
        record_queries(
            database.run_atomic_in(&context, "count.method.in", async |scope| {
                scope
                    .application(async |sql| {
                        sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
                            .fetch_one(sql.executor())
                            .await
                    })
                    .await
            }),
        )
        .await;
    let reused_pid = result?;
    assert_eq!(reused_pid, pid);
    let revalidates = usize::from(kind == ProfileKind::WithSetting);
    assert_breakdown(
        "idle PgProfiledPool::run_atomic_in",
        &queries,
        Expected {
            total: 6,
            resets: 0,
            applies: 0,
            revalidates,
            validations: 3,
            releases: 1,
        },
    );
    wait_for_idle(database).await?;

    let value = database
        .run_atomic_with_in(
            &context,
            "count.method.with_in",
            &Policy,
            async |mut scope| {
                scope
                    .sql(async |sql| {
                        Ok(sqlx::query_scalar::<_, i64>("SELECT 44::bigint")
                            .fetch_one(sql.executor())
                            .await?)
                    })
                    .await
            },
        )
        .await?;
    assert_eq!(value, 44);
    wait_for_idle(database).await?;

    let value = database
        .run_atomic_fail_fast_with_in(
            &context,
            "count.method.fast_in",
            &Policy,
            async |mut scope| {
                scope
                    .sql(async |sql| {
                        Ok(sqlx::query_scalar::<_, i64>("SELECT 45::bigint")
                            .fetch_one(sql.executor())
                            .await?)
                    })
                    .await
            },
        )
        .await?;
    assert_eq!(value, 45);
    assert_reused(database, pid).await?;
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProfileKind {
    Plain,
    WithSetting,
}

async fn check_idle(database: &PgProfiledPool, kind: ProfileKind) -> Result {
    let mut seed = bounded(database.pool().acquire()).await??;
    let (idle_pid, baseline_tenant): (i32, Option<String>) =
        sqlx::query_as("SELECT pg_backend_pid(), current_setting('app.tenant', true)")
            .fetch_one(&mut *seed)
            .await?;
    sqlx::raw_sql("CREATE TEMP TABLE pool_runner_temp(id int); SET app.tenant = 'stale'")
        .execute(&mut *seed)
        .await?;
    drop(seed);
    wait_for_idle(database).await?;

    let (result, queries) = record_queries(run_atomic_profiled_pool(database, async |scope| {
        scope
            .application(async |sql| {
                sqlx::query_as::<_, (i32, Option<String>, Option<String>)>(
                    "SELECT pg_backend_pid(), to_regclass('pg_temp.pool_runner_temp')::text, current_setting('app.tenant', true)",
                )
                .fetch_one(sql.executor())
                .await
            })
            .await
    }))
    .await;
    let (used_pid, temp, tenant) = result?;
    assert_eq!(used_pid, idle_pid);
    assert_eq!(temp, None);
    let expected_tenant = match kind {
        ProfileKind::Plain => baseline_tenant.as_deref().unwrap_or(""),
        ProfileKind::WithSetting => "expected",
    };
    assert_ne!(tenant.as_deref(), Some("stale"));
    assert_eq!(tenant.as_deref(), Some(expected_tenant));
    let revalidates = usize::from(kind == ProfileKind::WithSetting);
    assert_breakdown(
        "idle run_atomic_profiled_pool",
        &queries,
        Expected {
            total: 6,
            resets: 0,
            applies: 0,
            revalidates,
            validations: 3,
            releases: 1,
        },
    );
    assert_reused(database, used_pid).await?;
    Ok(())
}

async fn check_guards(
    database: &PgProfiledPool,
    observer: &mut sqlx::PgConnection,
    schema: &str,
    kind: ProfileKind,
) -> Result {
    let mut boundary_pid = None;
    let error = run_atomic_profiled_pool(database, async |scope| {
        scope
            .application(async |sql| {
                boundary_pid = Some(super::pid(sql).await?);
                sqlx::raw_sql("COMMIT").execute(sql.executor()).await?;
                Ok::<_, sqlx::Error>(())
            })
            .await
    })
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Err(PgScopeError::Terminal(PgScopeFailure::Transaction(_))),
            cause: PgScopeLoss::Transaction(ref cause),
        }) if matches!(cause.as_ref(), PgTransactionError::TransactionBoundaryLost)
    ));
    assert_retired(database, boundary_pid.unwrap()).await?;

    if kind == ProfileKind::Plain {
        return Ok(());
    }
    let error = run_atomic_profiled_pool_fail_fast_with(database, &Policy, async |mut scope| {
        scope
            .sql(async |_| {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
                    .execute(&mut *observer)
                    .await?;
                Err::<(), _>(Failure::Rejected("external drift"))
            })
            .await?;
        Ok(1)
    })
    .await
    .unwrap_err();
    let Failure::Completion(outcome) = error else {
        panic!("expected ScopeLost after schema loss during fail-fast rejection, got {error:?}");
    };
    let PgAtomicUncertainty::ScopeLost {
        result: Err(Failure::Scope(failure)),
        cause: PgScopeLoss::Transaction(cause),
    } = *outcome
    else {
        panic!("expected ScopeLost with transaction loss, got {outcome:?}");
    };
    let PgScopeFailure::Recovery {
        application: Failure::Rejected("external drift"),
        recovery,
    } = *failure
    else {
        panic!("expected recovery failure retaining external drift rejection, got {failure:?}");
    };
    assert!(Arc::ptr_eq(&cause, &recovery));
    let PgTransactionError::Query(query_error) = cause.as_ref() else {
        panic!("expected profile mismatch query error, got {cause:?}");
    };
    let sqlx::Error::Configuration(inner) = query_error.native() else {
        panic!(
            "expected configuration profile mismatch, got {:?}",
            query_error.native()
        );
    };
    assert!(
        inner.downcast_ref::<PgProfileError>().is_some(),
        "expected PgProfileError after schema loss, got {inner:?}"
    );
    assert_eq!(database.pool().size(), 0);
    assert_eq!(database.pool().num_idle(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_pool_direct_runners_trim_fresh_reset_and_keep_guards() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!("profiled_pool_direct_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&mut fixture.observer)
        .await?;
    let options = fixture.pool.connect_options().as_ref().clone();
    let login = options.get_username().to_owned();

    let body = async {
        for kind in [ProfileKind::Plain, ProfileKind::WithSetting] {
            let schemas = match kind {
                ProfileKind::Plain => vec!["public".into()],
                ProfileKind::WithSetting => vec!["public".into(), schema.clone()],
            };
            let mut profile = PgSessionProfile::for_connect_options(
                &options,
                &login,
                schemas,
                PgSessionTimeouts::disabled(),
            )?;
            if kind == ProfileKind::WithSetting {
                profile = profile
                    .with_setting("app.tenant", "expected")?
                    .with_application_name("profiled-pool-runners")?;
            }
            let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
                options.clone(),
                profile,
                PgPoolOptions::new().max_connections(1).min_connections(0),
            )?;
            let check = async {
                check_fresh(&database).await?;
                check_methods(&database, kind).await?;
                check_idle(&database, kind).await?;
                check_guards(&database, &mut fixture.observer, &schema, kind).await
            }
            .await;
            combine(check, bounded(database.pool().close()).await)?;
        }
        Ok(())
    }
    .await;

    let drop_schema = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema}"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture.finish(combine(body, drop_schema)).await
}
