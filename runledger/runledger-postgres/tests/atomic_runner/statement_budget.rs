use super::query_recorder::record_queries;
use runledger_postgres::{
    PgFailurePolicy, PgScopeFailure, PgScopeLoss, PgScopeRolledBack, PgSessionProfile,
    PgSessionTimeouts, PgTransactionError, RunledgerDatabase, run_atomic,
    run_atomic_fail_fast_with, run_atomic_with,
};
use runledger_test_support::{setup_unmigrated_ephemeral_pool, teardown_ephemeral_pool};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{fmt, time::Duration};

#[derive(Debug, Eq, PartialEq)]
struct StatementBreakdown {
    total: usize,
    overhead: usize,
    rollbacks: usize,
    discards: usize,
    applies: usize,
    set_roles: usize,
    revalidates: usize,
    validations: usize,
    begins: usize,
    xid_reads: usize,
    savepoints: usize,
    body_queries: usize,
    releases: usize,
    commits: usize,
}

const EXPECTED_FRESH_PLAIN: StatementBreakdown = StatementBreakdown {
    total: 13,
    overhead: 12,
    rollbacks: 1,
    discards: 1,
    applies: 1,
    set_roles: 1,
    revalidates: 0,
    validations: 3,
    begins: 1,
    xid_reads: 1,
    savepoints: 1,
    body_queries: 1,
    releases: 1,
    commits: 1,
};

const EXPECTED_FRESH_FAST: StatementBreakdown = StatementBreakdown {
    total: 12,
    overhead: 11,
    releases: 0,
    ..EXPECTED_FRESH_PLAIN
};

const EXPECTED_IDLE_PLAIN: StatementBreakdown = StatementBreakdown {
    total: 9,
    overhead: 8,
    rollbacks: 0,
    discards: 0,
    applies: 0,
    set_roles: 0,
    ..EXPECTED_FRESH_PLAIN
};

const EXPECTED_IDLE_SETTING: StatementBreakdown = StatementBreakdown {
    total: 10,
    overhead: 9,
    revalidates: 1,
    ..EXPECTED_IDLE_PLAIN
};

fn checked_breakdown(label: &str, queries: &[String], body_sql: &str) -> StatementBreakdown {
    let n = |predicate: &dyn Fn(&str) -> bool| queries.iter().filter(|s| predicate(s)).count();
    let body_queries = n(&|s| s == body_sql);
    let actual = StatementBreakdown {
        total: queries.len(),
        overhead: queries.len().saturating_sub(body_queries),
        rollbacks: n(&|s| s == "ROLLBACK"),
        discards: n(&|s| s == "DISCARD ALL"),
        applies: n(&|s| {
            s.starts_with("SELECT pg_catalog.set_config(setting.name, setting.value, false)")
        }),
        set_roles: n(&|s| s.starts_with("SET ROLE ")),
        revalidates: n(&|s| {
            s.starts_with(
                "SELECT pg_catalog.set_config(setting.name, pg_catalog.current_setting(setting.name), false)",
            )
        }),
        validations: n(&|s| {
            s.starts_with("SELECT session_user::text AS login, current_user::text AS role,")
        }),
        begins: n(&|s| s == "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE"),
        xid_reads: n(&|s| s == "SELECT pg_catalog.pg_current_xact_id()::text"),
        savepoints: n(&|s| s.starts_with("SAVEPOINT batter_")),
        body_queries,
        releases: n(&|s| s.starts_with("RELEASE SAVEPOINT batter_")),
        commits: n(&|s| s == "COMMIT"),
    };
    let accounted = actual.rollbacks
        + actual.discards
        + actual.applies
        + actual.set_roles
        + actual.revalidates
        + actual.validations
        + actual.begins
        + actual.xid_reads
        + actual.savepoints
        + actual.body_queries
        + actual.releases
        + actual.commits;
    assert_eq!(
        accounted, actual.total,
        "{label}: unaccounted statements in {queries:#?}"
    );
    actual
}

#[derive(Debug)]
struct BudgetError(String);

impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<sqlx::Error> for BudgetError {
    fn from(error: sqlx::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<PgScopeRolledBack> for BudgetError {
    fn from(error: PgScopeRolledBack) -> Self {
        Self(format!("{error:?}"))
    }
}

struct BudgetPolicy;

impl PgFailurePolicy<i32> for BudgetPolicy {
    type Error = BudgetError;
    fn begin_failed(&self, cause: PgTransactionError) -> BudgetError {
        BudgetError(format!("begin: {cause}"))
    }
    fn scope_lost(&self, failure: PgScopeFailure<BudgetError>) -> BudgetError {
        BudgetError(format!("scope: {failure:?}"))
    }
    fn commit_unconfirmed(&self, output: i32, cause: PgTransactionError) -> BudgetError {
        BudgetError(format!("commit({output}): {cause}"))
    }
    fn rollback_unconfirmed(
        &self,
        rejection: BudgetError,
        cause: PgTransactionError,
    ) -> BudgetError {
        BudgetError(format!("rollback({rejection}): {cause}"))
    }
    fn scope_lost_after_body(
        &self,
        result: Result<i32, BudgetError>,
        cause: PgScopeLoss,
    ) -> BudgetError {
        BudgetError(format!("lost({result:?}): {cause}"))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProfileKind {
    Plain,
    WithSetting,
}

fn lazy_database(admin: &PgPool, kind: ProfileKind) -> RunledgerDatabase {
    let options = (*admin.connect_options()).clone();
    let login = options.get_username().to_owned();
    let mut profile = PgSessionProfile::new(
        &login,
        &login,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid profile");
    if kind == ProfileKind::WithSetting {
        profile = profile
            .with_setting("app.tenant", "expected")
            .expect("valid custom setting");
    }
    runledger_postgres::low_level::connect_database_lazy(
        options,
        profile,
        PgPoolOptions::new().max_connections(1).min_connections(0),
    )
    .expect("lazy RunledgerDatabase")
}

async fn assert_retired(database: &RunledgerDatabase, admin: &PgPool, retired_pid: i32) {
    assert_eq!(database.pool().num_idle(), 0);
    let next_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(database.pool())
        .await
        .expect("next backend pid");
    assert_ne!(next_pid, retired_pid);
    tokio::time::timeout(Duration::from_secs(10), async {
        while sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
        )
        .bind(retired_pid)
        .fetch_one(admin)
        .await
        .expect("check retired backend exit")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retired PostgreSQL backend exited");
}

async fn wait_for_idle(database: &RunledgerDatabase) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while database.pool().num_idle() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("released connection returns to idle");
}

async fn fetch_pid_and_xid(
    sql: &mut runledger_postgres::PgScopedSql<'_>,
    body_sql: &'static str,
) -> Result<i32, sqlx::Error> {
    let (pid, xid) = sqlx::query_as::<_, (i32, Option<String>)>(body_sql)
        .fetch_one(sql.executor())
        .await?;
    assert!(xid.is_some());
    Ok(pid)
}

enum FreshMode {
    Plain,
    Policy,
    FailFast,
}

async fn measure_fresh(
    admin: &PgPool,
    body_sql: &'static str,
    mode: FreshMode,
) -> StatementBreakdown {
    let db = lazy_database(admin, ProfileKind::Plain);
    let (label, pid, queries) = match mode {
        FreshMode::Plain => {
            let (res, q) = record_queries(run_atomic(&db, async |mut scope| {
                scope
                    .application(async |sql| fetch_pid_and_xid(sql, body_sql).await)
                    .await
            }))
            .await;
            ("fresh run_atomic", res.expect("fresh run_atomic"), q)
        }
        FreshMode::Policy => {
            let (res, q) =
                record_queries(run_atomic_with(&db, &BudgetPolicy, async |mut scope| {
                    scope
                        .sql(async |sql| Ok(fetch_pid_and_xid(sql, body_sql).await?))
                        .await
                }))
                .await;
            (
                "fresh run_atomic_with",
                res.expect("fresh run_atomic_with"),
                q,
            )
        }
        FreshMode::FailFast => {
            let (res, q) = record_queries(run_atomic_fail_fast_with(
                &db,
                &BudgetPolicy,
                async |mut scope| {
                    scope
                        .sql(async |sql| Ok(fetch_pid_and_xid(sql, body_sql).await?))
                        .await
                },
            ))
            .await;
            (
                "fresh run_atomic_fail_fast_with",
                res.expect("fresh run_atomic_fail_fast_with"),
                q,
            )
        }
    };
    assert_retired(&db, admin, pid).await;
    db.pool().close().await;
    checked_breakdown(label, &queries, body_sql)
}

async fn measure_idle(admin: &PgPool, kind: ProfileKind) -> StatementBreakdown {
    let body_sql = "SELECT pg_backend_pid(), pg_catalog.pg_current_xact_id_if_assigned()::text, to_regclass('pg_temp.rl_idle_temp')::text, current_setting('app.tenant', true)";
    let db = lazy_database(admin, kind);
    let (idle_pid, baseline_tenant): (i32, Option<String>) = {
        let mut conn = db.pool().acquire().await.expect("seed idle connection");
        let baseline: (i32, Option<String>) =
            sqlx::query_as("SELECT pg_backend_pid(), current_setting('app.tenant', true)")
                .fetch_one(&mut *conn)
                .await
                .expect("seed baseline");
        sqlx::raw_sql("CREATE TEMP TABLE rl_idle_temp(id int); SET app.tenant = 'stale'")
            .execute(&mut *conn)
            .await
            .expect("contaminate idle session");
        baseline
    };
    wait_for_idle(&db).await;

    let (res, queries) = record_queries(run_atomic(&db, async |mut scope| {
        scope
            .application(async |sql| {
                sqlx::query_as::<_, (i32, Option<String>, Option<String>, Option<String>)>(body_sql)
                    .fetch_one(sql.executor())
                    .await
            })
            .await
    }))
    .await;
    let (used_pid, xid, temp, tenant) = res.expect("idle run_atomic");
    assert_eq!(used_pid, idle_pid);
    assert!(xid.is_some());
    assert_eq!(temp, None);
    let expected_tenant = match kind {
        ProfileKind::Plain => baseline_tenant.as_deref().unwrap_or(""),
        ProfileKind::WithSetting => "expected",
    };
    assert_ne!(tenant.as_deref(), Some("stale"));
    assert_eq!(tenant.as_deref(), Some(expected_tenant));
    assert_retired(&db, admin, used_pid).await;
    db.pool().close().await;
    let label = match kind {
        ProfileKind::Plain => "idle run_atomic (plain)",
        ProfileKind::WithSetting => "idle run_atomic (with setting)",
    };
    checked_breakdown(label, &queries, body_sql)
}

#[tokio::test]
async fn run_atomic_uses_profiled_pool_birth_without_duplicate_reset() {
    let (admin, fixture) = setup_unmigrated_ephemeral_pool("atomic_budget", 4).await;
    let body_sql = "SELECT pg_backend_pid(), pg_catalog.pg_current_xact_id_if_assigned()::text";
    let fresh_plain = measure_fresh(&admin, body_sql, FreshMode::Plain).await;
    let fresh_with = measure_fresh(&admin, body_sql, FreshMode::Policy).await;
    let fresh_fast = measure_fresh(&admin, body_sql, FreshMode::FailFast).await;
    let idle_plain = measure_idle(&admin, ProfileKind::Plain).await;
    let idle_setting = measure_idle(&admin, ProfileKind::WithSetting).await;
    teardown_ephemeral_pool(admin, fixture).await;

    assert_eq!(fresh_plain, EXPECTED_FRESH_PLAIN);
    assert_eq!(fresh_with, EXPECTED_FRESH_PLAIN);
    assert_eq!(fresh_fast, EXPECTED_FRESH_FAST);
    assert_eq!(idle_plain, EXPECTED_IDLE_PLAIN);
    assert_eq!(idle_setting, EXPECTED_IDLE_SETTING);
}
