use super::{
    fixture,
    policy::{Failure, Policy},
    profiled_atomic::{assert_retired, wait_for_idle},
    support::{Result, bounded, combine},
};
use batter_core::operation::{OperationContext, OperationError, OperationOwner};
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgProfiledPool, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgSessionProfile, PgSessionTimeouts, PgTransactionError, run_atomic_profiled_fail_fast_with_in,
    run_atomic_profiled_in,
};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

async fn check_boundary_loss(database: &PgProfiledPool, context: &OperationContext) -> Result {
    let mut boundary_pid = None;
    let error = run_atomic_profiled_in(database, context, "check.boundary", async |scope| {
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
        OperationError::Failed(PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Err(PgScopeError::Terminal(PgScopeFailure::Transaction(_))),
            cause: PgScopeLoss::Transaction(ref cause),
        })) if matches!(cause.as_ref(), PgTransactionError::TransactionBoundaryLost)
    ));
    assert_retired(database, boundary_pid.unwrap()).await
}

async fn check_fail_fast_rollback_validation(
    database: &PgProfiledPool,
    observer: &mut sqlx::PgConnection,
    context: &OperationContext,
    schema: &str,
) -> Result {
    // External schema loss survives ROLLBACK TO SAVEPOINT; fail-fast rejection
    // must still run validate() before ROLLBACK rather than reporting clean rejection.
    let mut drift_pid = None;
    let error = run_atomic_profiled_fail_fast_with_in(
        database,
        context,
        "check.fast.drift",
        &Policy,
        async |mut scope| {
            scope
                .sql(async |sql| {
                    drift_pid = Some(super::pid(sql).await?);
                    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
                        .execute(&mut *observer)
                        .await?;
                    Err::<(), _>(Failure::Rejected("external drift"))
                })
                .await?;
            Ok(1)
        },
    )
    .await
    .unwrap_err();
    let OperationError::Failed(Failure::Completion(outcome)) = error else {
        panic!("expected ScopeLost after schema loss during fail-fast rejection, got {error:?}");
    };
    assert!(matches!(
        *outcome,
        PgAtomicUncertainty::ScopeLost {
            result: Err(Failure::Scope(ref failure)),
            cause: PgScopeLoss::Transaction(_),
        } if matches!(**failure, PgScopeFailure::Recovery { application: Failure::Rejected(_), .. })
    ));
    assert!(drift_pid.is_some());
    assert_eq!(database.pool().num_idle(), 0);
    Ok(())
}

async fn check_fail_fast_rejection_retires(
    database: &PgProfiledPool,
    context: &OperationContext,
) -> Result {
    let mut rejected_pid = None;
    let error = run_atomic_profiled_fail_fast_with_in(
        database,
        context,
        "check.fast.reject",
        &Policy,
        async |mut scope| {
            scope
                .sql(async |sql| {
                    rejected_pid = Some(super::pid(sql).await?);
                    Err::<(), _>(Failure::Rejected("clean rejection"))
                })
                .await?;
            Ok(1)
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        OperationError::Failed(Failure::Rejected("clean rejection"))
    ));
    assert_retired(database, rejected_pid.unwrap()).await
}

async fn check_revoked_idle(
    database: &PgProfiledPool,
    observer: &mut sqlx::PgConnection,
    context: &OperationContext,
    schema: &str,
) -> Result {
    let idle = bounded(database.pool().acquire()).await??;
    drop(idle);
    wait_for_idle(database).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
        .execute(observer)
        .await?;
    let error = run_atomic_profiled_in(database, context, "check.revoked", async |_| {
        panic!("revoked idle session must not invoke atomic body");
        #[expect(unreachable_code, reason = "names the return type")]
        Ok::<(), ()>(())
    })
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        OperationError::Failed(PgAtomicError::Begin(_))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_pool_atomic_keeps_continuity_retirement_and_fail_fast_rollback_check() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!("profiled_atomic_{}", fixture.key);
    let fast_schema = format!("profiled_atomic_fast_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}; CREATE SCHEMA {fast_schema}"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let options = fixture.pool.connect_options().as_ref().clone();
    let login = options.get_username().to_owned();
    let pool_options = || {
        PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(Duration::from_millis(500))
    };
    let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
        options.clone(),
        PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into(), schema.clone()],
            PgSessionTimeouts::disabled(),
        )?
        .with_setting("app.tenant", "original")?,
        pool_options(),
    )?;
    let fast_database = batter_sqlx::low_level::connect_profiled_pool_lazy(
        options,
        PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into(), fast_schema.clone()],
            PgSessionTimeouts::disabled(),
        )?,
        pool_options(),
    )?;
    let context = OperationOwner::new(Duration::from_secs(10))?.into_context();

    let body = async {
        check_boundary_loss(&database, &context).await?;
        check_fail_fast_rejection_retires(&database, &context).await?;
        check_fail_fast_rollback_validation(
            &fast_database,
            &mut fixture.observer,
            &context,
            &fast_schema,
        )
        .await?;
        check_revoked_idle(&database, &mut fixture.observer, &context, &schema).await
    }
    .await;

    let close = combine(
        bounded(database.pool().close()).await,
        bounded(fast_database.pool().close()).await,
    );
    let drop_schemas = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema}; DROP SCHEMA IF EXISTS {fast_schema}"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture
        .finish(combine(body, combine(close, drop_schemas)))
        .await
}
