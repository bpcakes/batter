//! Ignored in ordinary gates; scripts/test_sqlx_live.sh requires every case.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use batter_core::{
    BoxError, RegistrationError,
    cleanup::{CleanupBudget, CleanupOutcome, CleanupRecord, CleanupReport},
    command::{Command, CommandCause},
    lifecycle::{ShutdownBudget, Supervisor},
    operation::{Interruption, OperationContext},
    startup::Startup,
};
use batter_sqlx::{SqlxFailure, probe};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

type Result<T = ()> = std::result::Result<T, BoxError>;

fn cleanup_budget() -> CleanupBudget {
    CleanupBudget::new(
        Duration::from_secs(3),
        Duration::from_secs(2),
        Duration::from_secs(1),
    )
    .unwrap()
}

fn operation() -> OperationContext {
    batter_core::operation::OperationOwner::new(Duration::from_secs(8))
        .unwrap()
        .into_context()
}

fn options() -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(Duration::from_secs(2))
}

fn require_no_ambient_hostaddr() {
    assert!(
        std::env::var_os("PGHOSTADDR").is_none(),
        "unset PGHOSTADDR before running live PostgreSQL suites"
    );
}

fn connection() -> PgConnectOptions {
    require_no_ambient_hostaddr();
    PgConnectOptions::from_str(
        &std::env::var("DATABASE_URL").expect("explicit live runner requires DATABASE_URL"),
    )
    .expect("runner supplied a native PostgreSQL URL")
}

fn authentication_connections() -> (PgConnectOptions, PgConnectOptions) {
    require_no_ambient_hostaddr();
    let accepted = PgConnectOptions::from_str(
        &std::env::var("BATTER_SQLX_AUTH_ACCEPT_URL")
            .expect("live runner requires a password-authenticated PostgreSQL URL"),
    )
    .expect("runner supplied a native password-authenticated PostgreSQL URL");
    let rejected = accepted
        .clone()
        .password("batter-live-suite-deliberately-invalid-password");
    (accepted, rejected)
}

fn supervisor() -> Supervisor {
    Supervisor::new(
        ShutdownBudget::new(
            Duration::from_secs(2),
            Duration::from_secs(1),
            Duration::from_secs(1),
            cleanup_budget(),
        )
        .unwrap(),
    )
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !predicate() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observable native transition timed out");
}

fn assert_cleanup(cleanup: &CleanupReport, names: &[&str]) {
    assert!(cleanup.is_success(), "{cleanup:?}");
    assert!(cleanup.skipped.is_empty());
    assert_eq!(
        cleanup
            .records
            .iter()
            .map(|record| record.name)
            .collect::<Vec<_>>(),
        names
    );
}

async fn assert_native_closed(pool: &PgPool) {
    native_closed_oracle(pool).await.unwrap();
}

async fn assert_closed(pool: &PgPool, cleanup: &CleanupReport, names: &[&str]) {
    cleanup_oracle(cleanup, pool, names).await.unwrap();
}

async fn native_closed_oracle(pool: &PgPool) -> Result {
    if pool.size() != 0
        || !pool.is_closed()
        || !matches!(pool.acquire().await, Err(sqlx::Error::PoolClosed))
    {
        return Err(std::io::Error::other("native pool close was not settled").into());
    }
    Ok(())
}

async fn cleanup_oracle(cleanup: &CleanupReport, pool: &PgPool, names: &[&str]) -> Result {
    let actual_names = cleanup
        .records
        .iter()
        .map(|record| record.name)
        .collect::<Vec<_>>();
    if !cleanup.is_success() || !cleanup.skipped.is_empty() || actual_names.as_slice() != names {
        return Err(std::io::Error::other("pool cleanup record was not successful").into());
    }
    native_closed_oracle(pool).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn command_query_closes_owned_pool() -> Result {
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let pool = pool_in(
                scope.reserve_cleanup("postgres.pool")?,
                options(),
                connection(),
            );
            *published.lock().unwrap() = Some(pool.clone());
            let answer: i32 = sqlx::query_scalar("SELECT 1::int4")
                .fetch_one(&pool)
                .await?;
            Ok::<_, BoxError>(answer)
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert_eq!(report.work.as_ref().unwrap(), &1);
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["postgres.pool"]).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn startup_query_joins_before_pool_close() -> Result {
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let stopped = events.clone();
    let finalized = events.clone();
    let starting = Startup::new(supervisor(), operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let pool = pool_in(
                scope.supervisor().reserve_cleanup("postgres.pool")?,
                options(),
                connection(),
            );
            *published.lock().unwrap() = Some(pool.clone());
            let answer: i32 = sqlx::query_scalar("SELECT 1::int4")
                .fetch_one(&pool)
                .await?;
            assert_eq!(answer, 1);
            scope
                .supervisor()
                .reserve_cleanup("dependent")?
                .register(move || async move {
                    finalized.lock().unwrap().push("dependent");
                    Ok(())
                });
            scope
                .supervisor()
                .register("worker", move |startup| async move {
                    let shutdown = startup.acknowledge_started();
                    shutdown.draining().await;
                    stopped.lock().unwrap().push("worker");
                    Ok(shutdown.stopped())
                })?;
            Ok::<_, BoxError>(())
        })
    })
    .start();
    let running = starting.finish().await.unwrap();
    running.status().wait_ready().await.unwrap();
    running.handle().request();
    let report = running.wait().await.unwrap();
    assert!(report.is_success(), "{report:?}");
    assert_eq!(*events.lock().unwrap(), ["worker", "dependent"]);
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, &report.cleanup, &["dependent", "postgres.pool"]).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn invalid_slot_prevents_pool_construction() -> Result {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let slot = scope.reserve_cleanup("")?;
            counted.fetch_add(1, Ordering::SeqCst);
            drop(pool_in(slot, options(), connection()));
            Ok::<_, RegistrationError>(())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(matches!(
        report.work,
        Err(CommandCause::Failed(RegistrationError::InvalidName))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(report.cleanup.as_ref().unwrap().records.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn duplicate_slot_prevents_second_pool() -> Result {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let first = pool_in(scope.reserve_cleanup("pool")?, options(), connection());
            *published.lock().unwrap() = Some(first);
            let second = scope.reserve_cleanup("pool")?;
            counted.fetch_add(1, Ordering::SeqCst);
            drop(pool_in(second, options(), connection()));
            Ok::<_, RegistrationError>(())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(matches!(
        report.work,
        Err(CommandCause::Failed(RegistrationError::Duplicate("pool")))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["pool"]).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn native_options_and_maintenance_are_preserved() -> Result {
    let connects = Arc::new(AtomicUsize::new(0));
    let counted = connects.clone();
    let inside = connects.clone();
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let native = options()
                .max_connections(4)
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None)
                .after_connect(move |connection, _| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        sqlx::query("SET application_name = 'batter_pool_ownership'")
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                });
            let pool = pool_in(scope.reserve_cleanup("pool")?, native, connection());
            *published.lock().unwrap() = Some(pool.clone());
            assert_eq!(pool.options().get_max_connections(), 4);
            assert_eq!(pool.options().get_min_connections(), 1);
            wait_until(|| inside.load(Ordering::SeqCst) >= 1).await;
            let name: String = sqlx::query_scalar("SHOW application_name")
                .fetch_one(&pool)
                .await?;
            assert_eq!(name, "batter_pool_ownership");
            Ok::<_, BoxError>(())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(report.is_success(), "{report:?}");
    assert!(connects.load(Ordering::SeqCst) >= 1);
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["pool"]).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn authentication_error_keeps_pool_cleanup() -> Result {
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let (accepted, rejected) = authentication_connections();
            let accepted_pool = pool_in(
                scope.reserve_cleanup("auth.control").unwrap(),
                options(),
                accepted,
            );
            let rejected_pool =
                pool_in(scope.reserve_cleanup("pool").unwrap(), options(), rejected);
            *published.lock().unwrap() = Some((accepted_pool.clone(), rejected_pool.clone()));
            assert!(
                probe(&accepted_pool, &operation()).await.is_ok(),
                "configured authentication control must complete a query"
            );
            probe(&rejected_pool, &operation()).await
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(matches!(
        &report.work,
        Err(CommandCause::Failed(batter_core::operation::OperationError::Failed(error)))
            if matches!(error.native(), sqlx::Error::Database(database)
                if database.code().as_deref() == Some("28P01"))
    ));
    let (accepted_pool, rejected_pool) = observed.lock().unwrap().clone().unwrap();
    assert_cleanup(report.cleanup.as_ref().unwrap(), &["pool", "auth.control"]);
    assert_native_closed(&rejected_pool).await;
    assert_native_closed(&accepted_pool).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn cancelled_acquisition_keeps_pool_cleanup() -> Result {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let command = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let target = PgConnectOptions::new_without_pgpass()
                .host("127.0.0.1")
                .hostaddr(address.ip())
                .port(address.port())
                .username("unused")
                .database("unused")
                .ssl_mode(PgSslMode::Disable);
            let pool = pool_in(
                scope.reserve_cleanup("pool")?,
                options().acquire_timeout(Duration::from_secs(20)),
                target,
            );
            *published.lock().unwrap() = Some(pool.clone());
            pool.acquire().await?;
            Ok::<_, BoxError>(())
        })
    })
    .start();
    let (socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await??;
    let observer = command.observer();
    drop(command);
    drop(socket);
    drop(listener);
    let report = observer.wait().await.unwrap();
    assert!(matches!(
        report.work,
        Err(CommandCause::Interrupted(Interruption::Cancelled))
    ));
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["pool"]).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn later_application_error_keeps_pool_cleanup() -> Result {
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let pool = pool_in(scope.reserve_cleanup("pool")?, options(), connection());
            *published.lock().unwrap() = Some(pool.clone());
            let _: i32 = sqlx::query_scalar("SELECT 1::int4")
                .fetch_one(&pool)
                .await?;
            Err::<(), BoxError>(std::io::Error::other("private-work-marker").into())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(matches!(&report.work, Err(CommandCause::Failed(error))
        if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.to_string() == "private-work-marker")));
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["pool"]).await;
    assert!(!format!("{report:?}").contains("private-work-marker"));
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn application_panic_keeps_pool_cleanup() -> Result {
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let pool = pool_in(scope.reserve_cleanup("pool")?, options(), connection());
            *published.lock().unwrap() = Some(pool.clone());
            let _: i32 = sqlx::query_scalar("SELECT 1::int4")
                .fetch_one(&pool)
                .await
                .unwrap();
            panic!("pool-application-panic-marker");
            #[expect(unreachable_code, reason = "names the return type")]
            Ok::<(), RegistrationError>(())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    let Err(CommandCause::Panicked(payload)) = &report.work else {
        panic!("application panic was not retained")
    };
    payload
        .try_inspect(|payload| {
            assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"pool-application-panic-marker")
            );
        })
        .unwrap();
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["pool"]).await;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn two_pools_close_after_dependents_in_lifo_order() -> Result {
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            let first = pool_in(scope.reserve_cleanup("first")?, options(), connection());
            let second = pool_in(scope.reserve_cleanup("second")?, options(), connection());
            let first_check = first.clone();
            let second_check = second.clone();
            sqlx::query("SELECT 1").execute(&first).await?;
            sqlx::query("SELECT 1").execute(&second).await?;
            scope
                .reserve_cleanup("dependent")?
                .register(move || async move {
                    assert!(!first_check.is_closed());
                    assert!(!second_check.is_closed());
                    Ok(())
                });
            *published.lock().unwrap() = Some((first, second));
            Ok::<_, BoxError>(())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        report
            .cleanup
            .as_ref()
            .unwrap()
            .records
            .iter()
            .map(|record| record.name)
            .collect::<Vec<_>>(),
        ["dependent", "second", "first"]
    );
    let (first, second) = observed.lock().unwrap().clone().unwrap();
    assert_native_closed(&second).await;
    assert_native_closed(&first).await;
    Ok(())
}

async fn held_checkout(release_before_timeout: CheckoutRelease) -> Result {
    let release_before_timeout = release_before_timeout == CheckoutRelease::BeforeTimeout;
    let budget = if release_before_timeout {
        cleanup_budget()
    } else {
        CleanupBudget::new(
            Duration::from_millis(100),
            Duration::from_millis(50),
            Duration::from_secs(1),
        )?
    };
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let (held_tx, held_rx) = oneshot::channel();
    let command = Command::new(operation(), budget, move |scope| {
        Box::pin(async move {
            let pool = pool_in(scope.reserve_cleanup("pool")?, options(), connection());
            *published.lock().unwrap() = Some(pool.clone());
            held_tx.send(pool.acquire().await?).unwrap();
            Ok::<_, BoxError>(())
        })
    })
    .start();
    let held = held_rx.await?;
    let pool = observed.lock().unwrap().clone().unwrap();
    let wait = tokio::spawn(async move { command.wait().await });
    wait_until(|| pool.is_closed()).await;
    if release_before_timeout {
        assert!(
            !wait.is_finished(),
            "the owning report completed while a checkout still held pool close"
        );
        drop(held);
        let report = wait.await??;
        assert_closed(&pool, report.cleanup.as_ref().unwrap(), &["pool"]).await;
    } else {
        let report = wait.await??;
        let cleanup = report.cleanup.as_ref().unwrap();
        assert!(!report.is_success());
        assert_eq!(cleanup.records[0].name, "pool");
        assert_eq!(cleanup.records[0].outcome, CleanupOutcome::TimedOut);
        drop(held);
        tokio::time::timeout(Duration::from_secs(2), pool.close()).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn held_checkout_delays_successful_close() -> Result {
    held_checkout(CheckoutRelease::BeforeTimeout).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn held_checkout_timeout_is_not_success() -> Result {
    held_checkout(CheckoutRelease::AfterTimeout).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn work_and_cleanup_failures_are_both_retained() -> Result {
    let observed = Arc::new(Mutex::new(None));
    let published = observed.clone();
    let report = Command::new(operation(), cleanup_budget(), move |scope| {
        Box::pin(async move {
            scope.reserve_cleanup("failed").unwrap().register(|| async {
                Err::<(), BoxError>(std::io::Error::other("private-cleanup-marker").into())
            });
            let pool = pool_in(
                scope.reserve_cleanup("pool").unwrap(),
                options(),
                connection(),
            );
            *published.lock().unwrap() = Some(pool.clone());
            let error = sqlx::query("SELECT 1 / 0")
                .execute(&pool)
                .await
                .unwrap_err();
            Err::<(), SqlxFailure>(error.into())
        })
    })
    .start()
    .wait()
    .await
    .unwrap();
    assert!(matches!(&report.work, Err(CommandCause::Failed(error))
        if matches!(error.native(), sqlx::Error::Database(database) if database.code().as_deref() == Some("22012"))));
    let cleanup = report.cleanup.as_ref().unwrap();
    assert_eq!(
        cleanup
            .records
            .iter()
            .map(|record| (record.name, record.outcome))
            .collect::<Vec<_>>(),
        [
            ("pool", CleanupOutcome::Succeeded),
            ("failed", CleanupOutcome::Failed)
        ]
    );
    let pool = observed.lock().unwrap().clone().unwrap();
    assert_native_closed(&pool).await;
    assert!(!format!("{report:?}").contains("private-cleanup-marker"));
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn ownership_oracles_reject_missing_and_premature_cleanup() -> Result {
    let missing = options().connect_lazy_with(connection());
    sqlx::query("SELECT 1").execute(&missing).await?;
    missing.close().await;
    assert!(
        cleanup_oracle(&CleanupReport::default(), &missing, &["pool"])
            .await
            .is_err()
    );

    let premature = options().connect_lazy_with(connection());
    let held = premature.acquire().await?;
    let closing = premature.clone();
    let close = tokio::spawn(async move { closing.close().await });
    wait_until(|| premature.is_closed()).await;
    let claimed = CleanupReport {
        records: vec![CleanupRecord {
            name: "pool",
            outcome: CleanupOutcome::Succeeded,
            error: None,
        }],
        skipped: Vec::new(),
    };
    assert!(claimed.is_success());
    assert_eq!(claimed.records[0].name, "pool");
    assert!(premature.is_closed());
    assert!(!close.is_finished());
    assert!(
        cleanup_oracle(&claimed, &premature, &["pool"])
            .await
            .is_err()
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(2), close).await??;
    assert!(
        cleanup_oracle(&claimed, &premature, &["pool"])
            .await
            .is_ok()
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CheckoutRelease {
    BeforeTimeout,
    AfterTimeout,
}

use batter_sqlx::low_level::pool_in;
