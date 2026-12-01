//! Commit-submission evidence: a session lost before COMMIT is never an
//! unconfirmed commit, and observed transaction control is never lost in
//! profile drift.
use super::policy::{Failure, Policy};
use super::*;
use batter_core::operation::{OperationError, OperationOwner};
use batter_sqlx::{
    PgAtomicError, PgAtomicScope, PgAtomicUncertainty, PgCommitNotSubmitted, PgPolicyScope,
    PgProfiledPool, PgScopeError, PgScopeFailure, PgScopeLoss, PgScopedSql, PgSessionProfile,
    PgSessionTimeouts, PgTransactionError,
};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::time::Duration;
use support::{OBSERVE, bounded, require};
use tokio::time::Instant;

pub(super) struct Sessions {
    pub(super) observer: PgPool,
    pub(super) database: PgProfiledPool,
    pub(super) profile: PgSessionProfile,
    pub(super) owner: OperationOwner,
}

impl Sessions {
    pub(super) fn new(pool: &PgPool) -> Result<Self> {
        let options = pool.connect_options();
        let login = options.get_username().to_owned();
        let profile = PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )?;
        Ok(Self {
            observer: PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy_with((*options).clone()),
            database: batter_sqlx::low_level::connect_profiled_pool_lazy(
                (*options).clone(),
                profile.clone(),
                PgPoolOptions::new().max_connections(1).min_connections(0),
            )?,
            profile,
            owner: OperationOwner::new(Duration::from_secs(30))?,
        })
    }

    pub(super) async fn close(self) {
        self.database.pool().close().await;
        self.observer.close().await;
    }
}

// Terminate a transaction's backend from outside and wait until it is gone, so
// the next statement on that session fails natively instead of racing it.
pub(super) async fn end_session(observer: &PgPool, pid: i32) -> Result {
    let terminated: bool = bounded(
        sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .fetch_one(observer),
    )
    .await??;
    require!(terminated, "backend termination was refused")?;
    let deadline = Instant::now() + OBSERVE;
    loop {
        let alive: bool = bounded(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)")
                .bind(pid)
                .fetch_one(observer),
        )
        .await??;
        if !alive {
            return Ok(());
        }
        require!(Instant::now() < deadline, "terminated backend remained")?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// One write inside a scope operation, which validates and returns normally.
// The caller then ends the session outside any operation, so the next
// statement is the runner's validation immediately before COMMIT.
async fn write(sql: &mut PgScopedSql<'_>, table: &str) -> std::result::Result<i32, sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} VALUES (1)"
    )))
    .execute(sql.executor())
    .await?;
    pid(sql).await
}

fn never_submitted<T: std::fmt::Debug + PartialEq, E>(
    runner: &str,
    evidence: &PgCommitNotSubmitted<T, E>,
    output: T,
) {
    assert!(
        matches!(evidence.result(), Ok(value) if *value == output),
        "{runner}: provisional output retained"
    );
    let PgScopeLoss::Transaction(cause) = evidence.cause() else {
        panic!("{runner}: a lost session is a native cause, not abandonment");
    };
    assert!(matches!(**cause, PgTransactionError::Query(_)), "{runner}");
}

type Lost = std::result::Result<i32, PgAtomicError<i32, PgScopeError<sqlx::Error>>>;
type BoundedLost =
    std::result::Result<i32, OperationError<PgAtomicError<i32, PgScopeError<sqlx::Error>>>>;

fn direct(runner: &str, outcome: Lost, output: i32) {
    let Err(PgAtomicError::CommitNotSubmitted(evidence)) = outcome else {
        panic!("{runner}: validation failure before COMMIT is never submitted");
    };
    never_submitted(runner, &evidence, output);
}

fn bounded_direct(runner: &str, outcome: BoundedLost, output: i32) {
    let Err(OperationError::Failed(error)) = outcome else {
        panic!("{runner}: the outcome is retained, not interrupted");
    };
    direct(runner, Err(error), output);
}

fn policy(runner: &str, outcome: std::result::Result<i64, Failure>, output: i64) {
    let Err(Failure::NotSubmitted(evidence)) = outcome else {
        panic!("{runner}: the policy receives never-submitted evidence");
    };
    never_submitted(runner, &evidence, output);
}

fn bounded_policy(
    runner: &str,
    outcome: std::result::Result<i64, OperationError<Failure>>,
    output: i64,
) {
    let Err(OperationError::Failed(error)) = outcome else {
        panic!("{runner}: the outcome is retained, not interrupted");
    };
    policy(runner, Err(error), output);
}

// The body writes once, then the session ends outside any operation.
async fn lose(
    scope: &mut PgAtomicScope,
    table: &str,
    observer: &PgPool,
    output: i32,
) -> std::result::Result<i32, PgScopeError<sqlx::Error>> {
    let backend = scope
        .application(async |sql| write(sql, table).await)
        .await?;
    end_session(observer, backend).await.expect("session ended");
    Ok(output)
}

async fn lose_with(
    scope: &mut PgPolicyScope<'_, i64, Policy>,
    table: &str,
    observer: &PgPool,
    output: i64,
) -> std::result::Result<i64, Failure> {
    let backend = scope.sql(async |sql| Ok(write(sql, table).await?)).await?;
    end_session(observer, backend).await.expect("session ended");
    Ok(output)
}

// The four runners returning `PgAtomicError`, directly or retained in a budget.
async fn through_outcome_runners(pool: &PgPool, sessions: &Sessions, table: &str) {
    let (observer, database) = (&sessions.observer, &sessions.database);
    let (profile, context) = (&sessions.profile, sessions.owner.context());
    let outcome =
        batter_sqlx::run_atomic(pool, async |scope| lose(scope, table, observer, 1).await);
    direct("run_atomic", outcome.await, 1);
    let outcome = batter_sqlx::run_atomic_profiled(pool, profile, async |scope| {
        lose(scope, table, observer, 2).await
    });
    direct("run_atomic_profiled", outcome.await, 2);
    let outcome = batter_sqlx::run_atomic_in(pool, context, "submit.lost", async |scope| {
        lose(scope, table, observer, 3).await
    });
    bounded_direct("run_atomic_in", outcome.await, 3);
    let outcome =
        batter_sqlx::run_atomic_profiled_in(database, context, "submit.lost", async |scope| {
            lose(scope, table, observer, 4).await
        });
    bounded_direct("run_atomic_profiled_in", outcome.await, 4);
}

// The four recoverable policy runners.
async fn through_policy_runners(pool: &PgPool, sessions: &Sessions, table: &str) {
    let (observer, database) = (&sessions.observer, &sessions.database);
    let (profile, context) = (&sessions.profile, sessions.owner.context());
    let outcome = batter_sqlx::run_atomic_with(pool, &Policy, async |mut scope| {
        lose_with(&mut scope, table, observer, 5).await
    });
    policy("run_atomic_with", outcome.await, 5);
    let outcome =
        batter_sqlx::run_atomic_profiled_with(pool, profile, &Policy, async |mut scope| {
            lose_with(&mut scope, table, observer, 6).await
        });
    policy("run_atomic_profiled_with", outcome.await, 6);
    let outcome = batter_sqlx::run_atomic_with_in(
        pool,
        context,
        "submit.lost",
        &Policy,
        async |mut scope| lose_with(&mut scope, table, observer, 7).await,
    );
    bounded_policy("run_atomic_with_in", outcome.await, 7);
    let outcome = batter_sqlx::run_atomic_profiled_with_in(
        database,
        context,
        "submit.lost",
        &Policy,
        async |mut scope| lose_with(&mut scope, table, observer, 8).await,
    );
    bounded_policy("run_atomic_profiled_with_in", outcome.await, 8);
}

// The four fail-fast policy runners.
async fn through_fail_fast_runners(pool: &PgPool, sessions: &Sessions, table: &str) {
    let (observer, database) = (&sessions.observer, &sessions.database);
    let (profile, context) = (&sessions.profile, sessions.owner.context());
    let outcome = batter_sqlx::run_atomic_fail_fast_with(pool, &Policy, async |mut scope| {
        lose_with(&mut scope, table, observer, 9).await
    });
    policy("run_atomic_fail_fast_with", outcome.await, 9);
    let outcome = batter_sqlx::run_atomic_profiled_fail_fast_with(
        pool,
        profile,
        &Policy,
        async |mut scope| lose_with(&mut scope, table, observer, 10).await,
    );
    policy("run_atomic_profiled_fail_fast_with", outcome.await, 10);
    let outcome = batter_sqlx::run_atomic_fail_fast_with_in(
        pool,
        context,
        "submit.lost",
        &Policy,
        async |mut scope| lose_with(&mut scope, table, observer, 11).await,
    );
    bounded_policy("run_atomic_fail_fast_with_in", outcome.await, 11);
    let outcome = batter_sqlx::run_atomic_profiled_fail_fast_with_in(
        database,
        context,
        "submit.lost",
        &Policy,
        async |mut scope| lose_with(&mut scope, table, observer, 12).await,
    );
    bounded_policy("run_atomic_profiled_fail_fast_with_in", outcome.await, 12);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn lost_session_before_commit_never_submits_through_every_runner() -> Result {
    let mut fixture = fixture().await?;
    let table = format!("batter_submit_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table}(id integer)"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let body = unwound(async {
        through_outcome_runners(&fixture.pool, &sessions, &table).await;
        through_policy_runners(&fixture.pool, &sessions, &table).await;
        through_fail_fast_runners(&fixture.pool, &sessions, &table).await;
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&mut fixture.observer)
                .await?;
        assert_eq!(
            count, 0,
            "no runner submitted COMMIT, so no write committed"
        );
        Ok(())
    })
    .await;
    sessions.close().await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&mut fixture.observer)
        .await
        .map(|_| ())
        .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn observed_transaction_change_outranks_profile_drift() -> Result {
    let mut fixture = fixture().await?;
    let table = format!("batter_change_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table}(id integer)"
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    // Commit the transaction, then drift the profile in the same statement:
    // the reading after the body finds the change, and the drift is never
    // checked in its place.
    let escape = format!("INSERT INTO {table} VALUES (1); COMMIT; SET search_path = pg_catalog");
    let body = unwound(async {
        let error =
            batter_sqlx::run_atomic_profiled(&fixture.pool, &sessions.profile, async |scope| {
                let failure = scope
                    .application(async |sql| {
                        sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                            .execute(sql.executor())
                            .await?;
                        Ok::<_, sqlx::Error>(())
                    })
                    .await
                    .unwrap_err();
                let PgScopeError::Terminal(PgScopeFailure::Transaction(cause)) = failure else {
                    panic!("the escape is terminal");
                };
                assert!(matches!(
                    *cause,
                    PgTransactionError::TransactionBoundaryLost
                ));
                Ok::<_, PgScopeError<sqlx::Error>>(5)
            })
            .await
            .unwrap_err();
        let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Ok(5),
            cause: PgScopeLoss::Transaction(cause),
        }) = error
        else {
            panic!("observed transaction control stays uncertain, never not-submitted");
        };
        assert!(matches!(
            *cause,
            PgTransactionError::TransactionBoundaryLost
        ));

        let tx = PgAtomicTransaction::begin_profiled(&fixture.pool, &sessions.profile).await?;
        let failure = tx
            .application(async |sql| {
                sqlx::raw_sql(sqlx::AssertSqlSafe(escape.clone()))
                    .execute(sql.executor())
                    .await?;
                Ok::<_, sqlx::Error>(())
            })
            .await
            .unwrap_err();
        assert!(matches!(
            failure,
            PgScopeError::Terminal(PgScopeFailure::Transaction(cause))
                if matches!(*cause, PgTransactionError::TransactionBoundaryLost)
        ));

        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&mut fixture.observer)
                .await?;
        assert_eq!(count, 2, "the body's own COMMIT published its writes");
        Ok(())
    })
    .await;
    sessions.close().await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&mut fixture.observer)
        .await
        .map(|_| ())
        .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}

// How a body drifts its profile in the statement that turns its transaction
// read-only.
#[derive(Clone, Copy, Debug)]
enum Drift {
    // A declared setting changes.
    Setting,
    // client_encoding changes to LATIN1, which can carry a declared 'café' but
    // not as UTF-8.
    Undecodable,
    // client_encoding changes to LATIN1, which cannot carry a declared '日本'
    // at all: sending it would fail the statement on the server.
    Unrepresentable,
}

// A body can make its transaction read-only mid-way. With the profile drifted
// as well, the reading still finds the original XID, so only the access-mode
// comparison tells the change apart, and it must outrank the drift: uncertain,
// with the access change retained. No profile check runs after body SQL, so
// no declared value is sent, whatever the session's encoding can carry.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn active_access_change_outranks_profile_drift() -> Result {
    let fixture = fixture().await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let labelled = sessions.profile.clone().with_setting("app.label", "café")?;
    let foreign = sessions.profile.clone().with_setting("app.label", "日本")?;
    let body = unwound(async {
        for (drift, profile, statement) in [
            (
                Drift::Setting,
                &sessions.profile,
                "SET LOCAL transaction_read_only = on; SET LOCAL row_security = off",
            ),
            (
                Drift::Undecodable,
                &labelled,
                "SET LOCAL transaction_read_only = on; SET LOCAL client_encoding = 'LATIN1'",
            ),
            (
                Drift::Unrepresentable,
                &foreign,
                "SET LOCAL transaction_read_only = on; SET LOCAL client_encoding = 'LATIN1'",
            ),
        ] {
            let mut received = None;
            let error = batter_sqlx::run_atomic_profiled(&fixture.pool, profile, async |scope| {
                let failure = scope
                    .application(async |sql| {
                        sqlx::raw_sql(statement).execute(sql.executor()).await?;
                        Ok::<_, sqlx::Error>(())
                    })
                    .await
                    .unwrap_err();
                let PgScopeError::Terminal(PgScopeFailure::Transaction(cause)) = failure else {
                    panic!("the access change is terminal ({drift:?})");
                };
                received = Some(cause);
                Ok::<_, PgScopeError<sqlx::Error>>(6)
            })
            .await
            .unwrap_err();
            let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
                result: Ok(6),
                cause: PgScopeLoss::Transaction(cause),
            }) = error
            else {
                panic!("an access change stays uncertain, never not-submitted ({drift:?})");
            };
            let received = received.ok_or("the body received the loss")?;
            require!(
                std::sync::Arc::ptr_eq(&cause, &received),
                "the retained cause is the one the body received"
            )?;
            require!(
                matches!(*cause, PgTransactionError::TransactionAccessChanged),
                format!("the access change outranks the drift ({drift:?})")
            )?;
        }
        Ok(())
    })
    .await;
    sessions.close().await;
    fixture.finish(body).await
}

// Another session drops a declared schema the body never uses while an
// operation runs, and the operation rejects. Recovery rolls back to and
// releases its savepoint, and its continuity reading identifies the original
// transaction, so the rejection comes back and the scope stays usable: no
// profile check runs after body SQL. The check before COMMIT finds the drift,
// and a rejection's ROLLBACK follows a continuity reading alone. Neither
// attempt commits anything.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn external_drift_during_a_rejected_operation_never_commits() -> Result {
    let mut fixture = fixture().await?;
    let table = format!("batter_released_{}", fixture.key);
    let schemas = [false, true].map(|reject| format!("released_{}_{reject}", fixture.key));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {}; CREATE SCHEMA {}; CREATE TABLE {table}(id integer)",
        schemas[0], schemas[1]
    )))
    .execute(&mut fixture.observer)
    .await?;
    let sessions = Sessions::new(&fixture.pool)?;
    let login = fixture.pool.connect_options().get_username().to_owned();
    let body = unwound(async {
        for (reject, schema) in [false, true].into_iter().zip(&schemas) {
            let profile = PgSessionProfile::new(
                &login,
                &login,
                vec!["public".into(), schema.clone()],
                PgSessionTimeouts::disabled(),
            )?;
            let outcome =
                batter_sqlx::run_atomic_profiled(&fixture.pool, &profile, async |scope| {
                    let rejected = scope
                        .application(async |sql| {
                            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                                "INSERT INTO {table} VALUES (1)"
                            )))
                            .execute(sql.executor())
                            .await?;
                            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
                                .execute(&sessions.observer)
                                .await?;
                            Err::<(), _>(sqlx::Error::Protocol("rejected".into()))
                        })
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(
                            rejected,
                            PgScopeError::Application(sqlx::Error::Protocol(_))
                        ),
                        "recovery identified the original transaction ({reject})"
                    );
                    if reject { Err(rejected) } else { Ok(8) }
                })
                .await;
            if reject {
                let Err(PgAtomicError::Rejected(PgScopeError::Application(_))) = outcome else {
                    panic!("a rejection's ROLLBACK follows a continuity reading alone");
                };
            } else {
                let Err(PgAtomicError::CommitNotSubmitted(evidence)) = outcome else {
                    panic!("the check before COMMIT finds the drift");
                };
                never_submitted("run_atomic_profiled", &evidence, 8);
            }
        }
        let rows: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&sessions.observer)
                .await?;
        require!(rows == 0, "nothing of either attempt committed")
    })
    .await;
    sessions.close().await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TABLE {table}; DROP SCHEMA IF EXISTS {}; DROP SCHEMA IF EXISTS {}",
        schemas[0], schemas[1]
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}
