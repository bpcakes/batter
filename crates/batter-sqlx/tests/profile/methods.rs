use batter_core::operation::{Interruption, OperationError, OperationOwner};
use batter_sqlx::{
    PgAtomicError, PgFailurePolicy, PgProfiledPool, PgScopeFailure, PgScopeLoss, PgScopeRolledBack,
    PgSessionProfile, PgSessionTimeouts, PgTransactionError,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{
    future::Future,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

struct ClosedPolicy;

#[derive(Debug)]
struct BeginQuery(PgTransactionError);

impl From<PgScopeRolledBack> for BeginQuery {
    fn from(_: PgScopeRolledBack) -> Self {
        panic!("closed or cancelled pool must not enter scope")
    }
}

impl PgFailurePolicy<()> for ClosedPolicy {
    type Error = BeginQuery;

    fn begin_failed(&self, cause: PgTransactionError) -> BeginQuery {
        BeginQuery(cause)
    }
    fn scope_lost(&self, _: PgScopeFailure<BeginQuery>) -> BeginQuery {
        panic!("closed or cancelled pool must not lose scope")
    }
    fn commit_unconfirmed(&self, _: (), _: PgTransactionError) -> BeginQuery {
        panic!("closed or cancelled pool must not commit")
    }
    fn rollback_unconfirmed(&self, _: BeginQuery, _: PgTransactionError) -> BeginQuery {
        panic!("closed or cancelled pool must not roll back")
    }
    fn scope_lost_after_body(&self, _: Result<(), BeginQuery>, _: PgScopeLoss) -> BeginQuery {
        panic!("closed or cancelled pool must not run body")
    }
}

fn lazy_database() -> PgProfiledPool {
    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(1)
        .username("login")
        .database("unused");
    let profile = PgSessionProfile::for_connect_options(
        &options,
        "serving",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap()
    .with_application_name("profiled-methods")
    .unwrap();
    batter_sqlx::low_level::connect_profiled_pool_lazy(
        options,
        profile,
        PgPoolOptions::new().min_connections(0),
    )
    .unwrap()
}

fn assert_send<F: Future + Send>(_: F) {}

fn assert_cancelled<T, E>(result: Result<T, OperationError<E>>) {
    assert!(matches!(
        result,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
}

#[tokio::test]
async fn profiled_pool_in_methods_do_not_acquire_when_unpolled_or_cancelled() {
    let database = lazy_database();
    let owner = OperationOwner::new(Duration::from_secs(1)).unwrap();
    let context = owner.context().clone();
    let called = AtomicUsize::new(0);

    assert_send(database.run_atomic(async |_| {
        called.fetch_add(1, Ordering::SeqCst);
        Ok::<(), ()>(())
    }));
    assert_send(
        database.run_atomic_in(&context, "methods.unpolled", async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        }),
    );
    assert_send(
        database.run_atomic_sql_in(&context, "methods.unpolled.sql", async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        }),
    );
    assert_send(database.run_atomic_with(&ClosedPolicy, async |_| {
        called.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    assert_send(database.run_atomic_with_in(
        &context,
        "methods.unpolled.with",
        &ClosedPolicy,
        async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    ));
    assert_send(
        database.run_atomic_fail_fast_with(&ClosedPolicy, async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    );
    assert_send(database.run_atomic_fail_fast_with_in(
        &context,
        "methods.unpolled.fast",
        &ClosedPolicy,
        async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    ));

    owner.cancel();

    assert_cancelled(
        database
            .run_atomic_in(&context, "methods.cancelled", async |_| {
                called.fetch_add(1, Ordering::SeqCst);
                Ok::<(), ()>(())
            })
            .await,
    );
    assert_cancelled(
        database
            .run_atomic_sql_in(&context, "methods.cancelled.sql", async |_| {
                called.fetch_add(1, Ordering::SeqCst);
                Ok::<(), ()>(())
            })
            .await,
    );
    assert_cancelled(
        database
            .run_atomic_with_in(
                &context,
                "methods.cancelled.with",
                &ClosedPolicy,
                async |_| {
                    called.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await,
    );
    assert_cancelled(
        database
            .run_atomic_fail_fast_with_in(
                &context,
                "methods.cancelled.fast",
                &ClosedPolicy,
                async |_| {
                    called.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await,
    );

    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert_eq!(database.pool().size(), 0);
    database.pool().close().await;
}

#[tokio::test]
async fn profiled_pool_methods_report_closed_pool_without_invoking_callback() {
    let database = lazy_database();
    database.pool().close().await;
    let context = OperationOwner::new(Duration::from_secs(1))
        .unwrap()
        .into_context();

    let Err(PgAtomicError::Begin(PgTransactionError::Query(cause))) = database
        .run_atomic(async |_| -> Result<(), ()> { panic!("closed pool") })
        .await
    else {
        panic!("expected begin query error for run_atomic");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));

    let Err(OperationError::Failed(PgAtomicError::Begin(PgTransactionError::Query(cause)))) =
        database
            .run_atomic_in(&context, "methods.closed.in", async |_| -> Result<(), ()> {
                panic!("closed pool")
            })
            .await
    else {
        panic!("expected begin query error for run_atomic_in");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));

    let Err(OperationError::Failed(PgAtomicError::Begin(PgTransactionError::Query(cause)))) =
        database
            .run_atomic_sql_in(
                &context,
                "methods.closed.sql_in",
                async |_| -> Result<(), ()> { panic!("closed pool") },
            )
            .await
    else {
        panic!("expected begin query error for run_atomic_sql_in");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));

    let Err(BeginQuery(PgTransactionError::Query(cause))) = database
        .run_atomic_with(&ClosedPolicy, async |_| panic!("closed pool"))
        .await
    else {
        panic!("expected begin query error for run_atomic_with");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));

    let Err(OperationError::Failed(BeginQuery(PgTransactionError::Query(cause)))) = database
        .run_atomic_with_in(
            &context,
            "methods.closed.with_in",
            &ClosedPolicy,
            async |_| panic!("closed pool"),
        )
        .await
    else {
        panic!("expected begin query error for run_atomic_with_in");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));

    let Err(BeginQuery(PgTransactionError::Query(cause))) = database
        .run_atomic_fail_fast_with(&ClosedPolicy, async |_| panic!("closed pool"))
        .await
    else {
        panic!("expected begin query error for run_atomic_fail_fast_with");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));

    let Err(OperationError::Failed(BeginQuery(PgTransactionError::Query(cause)))) = database
        .run_atomic_fail_fast_with_in(
            &context,
            "methods.closed.fast_in",
            &ClosedPolicy,
            async |_| panic!("closed pool"),
        )
        .await
    else {
        panic!("expected begin query error for run_atomic_fail_fast_with_in");
    };
    assert!(matches!(cause.native(), sqlx::Error::PoolClosed));
}
