use super::{
    fixture,
    policy::Policy,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::{OperationContext, OperationOwner};
use batter_sqlx::{
    PgProfiledPool, PgSessionProfile, PgSessionTimeouts, run_atomic_profiled_fail_fast_with_in,
    run_atomic_profiled_in, run_atomic_profiled_with_in,
};
use sqlx::postgres::PgPoolOptions;
use std::{
    future::Future,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, filter::LevelFilter, layer::Context, prelude::*};

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProfileKind {
    Plain,
    WithSetting,
}

#[derive(Clone, Default)]
struct RecordedQueries(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct QueryFields {
    summary: String,
    statement: String,
}

impl Visit for QueryFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "summary" => self.summary = value.to_owned(),
            "db.statement" => self.statement = value.to_owned(),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "summary" => self.summary = format!("{value:?}").trim_matches('"').to_owned(),
            "db.statement" => self.statement = format!("{value:?}").trim_matches('"').to_owned(),
            _ => {}
        }
    }
}

impl<S: Subscriber> Layer<S> for RecordedQueries {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut fields = QueryFields::default();
        event.record(&mut fields);
        let sql = if fields.statement.trim().is_empty() {
            fields.summary.trim().to_owned()
        } else {
            fields.statement.trim().to_owned()
        };
        self.0.lock().unwrap().push(sql);
    }
}

pub(super) async fn record_queries<T>(future: impl Future<Output = T>) -> (T, Vec<String>) {
    // Keep the bootstrap maximum OFF until the real dispatch finishes rebuilding
    // interest with two registrations. NoSubscriber has no max-level hint and
    // would enable macros during the single-dispatch initialization window.
    static SENTINEL: OnceLock<tracing::Dispatch> = OnceLock::new();
    SENTINEL.get_or_init(|| {
        tracing::Dispatch::new(tracing_subscriber::registry().with(LevelFilter::OFF))
    });

    let queries = RecordedQueries::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(queries.clone()));
    let future = tracing::dispatcher::with_default(&dispatch, || {
        batter_core::telemetry::with_current_dispatch(future)
    });
    let value = future.await;
    let recorded = queries.0.lock().unwrap().clone();
    (value, recorded)
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Expected {
    pub(super) total: usize,
    pub(super) resets: usize,
    pub(super) applies: usize,
    pub(super) revalidates: usize,
    pub(super) validations: usize,
    pub(super) releases: usize,
}

fn count_matching(queries: &[String], predicate: impl Fn(&str) -> bool) -> usize {
    queries.iter().filter(|sql| predicate(sql.as_str())).count()
}

pub(super) fn assert_breakdown(label: &str, queries: &[String], expected: Expected) {
    let actual = Expected {
        total: queries.len(),
        resets: count_matching(queries, |s| {
            s.contains("DEALLOCATE ALL") && s.contains("SET ROLE ")
        }),
        applies: count_matching(queries, |s| s.contains("applied AS MATERIALIZED")),
        revalidates: count_matching(queries, |s| s.contains("revalidated AS MATERIALIZED")),
        validations: count_matching(queries, |s| {
            s.contains("session_user::pg_catalog.text AS login")
        }),
        releases: count_matching(queries, |s| s.contains("RELEASE SAVEPOINT batter_")),
    };
    assert_eq!(actual, expected, "{label}: {queries:#?}");
    assert_eq!(
        (
            count_matching(queries, |s| {
                s.starts_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE;")
                    && s.contains("pg_catalog.pg_current_xact_id()::text")
            }),
            count_matching(queries, |s| {
                s.contains("SAVEPOINT batter_") && !s.contains("RELEASE SAVEPOINT batter_")
            }),
            count_matching(queries, |s| s == "COMMIT"),
        ),
        (1, 1, 1),
        "{label}: {queries:#?}"
    );
}

pub(super) async fn wait_for_idle(database: &PgProfiledPool) -> Result {
    bounded(async {
        while database.pool().num_idle() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
}

pub(super) async fn assert_reused(database: &PgProfiledPool, previous_pid: i32) -> Result {
    let mut next = bounded(database.pool().acquire()).await??.detach();
    let next_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut next)
        .await?;
    assert_eq!(
        next_pid, previous_pid,
        "confirmed commit retired a clean session"
    );
    Ok(())
}

pub(super) async fn assert_retired(database: &PgProfiledPool, previous_pid: i32) -> Result {
    assert_eq!(database.pool().num_idle(), 0);
    let mut next = bounded(database.pool().acquire()).await??;
    let next_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *next)
        .await?;
    assert_ne!(next_pid, previous_pid);
    drop(next);
    Ok(())
}

async fn seed_contaminated_idle(
    database: &PgProfiledPool,
    observer: &mut sqlx::PgConnection,
    key: i64,
    kind: ProfileKind,
) -> Result<i32> {
    let mut connection = bounded(database.pool().acquire()).await??;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *connection)
        .await?;
    sqlx::raw_sql("CREATE TEMP TABLE atomic_idle_temp(id integer); SET search_path = pg_catalog")
        .execute(&mut *connection)
        .await?;
    if kind == ProfileKind::WithSetting {
        sqlx::raw_sql("SET app.tenant = 'contaminated'")
            .execute(&mut *connection)
            .await?;
    }
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut *connection)
        .await?;
    let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(&mut *observer)
        .await?;
    require!(!available, "checked-out session must hold advisory lock")?;
    drop(connection);
    wait_for_idle(database).await?;
    Ok(pid)
}

async fn check_fresh_runners(database: &PgProfiledPool, context: &OperationContext) -> Result {
    let fresh_total = 7;
    let (result, queries) = record_queries(run_atomic_profiled_in(
        database,
        context,
        "count.fresh.in",
        async |scope| {
            scope
                .application(async |sql| {
                    sqlx::query_as::<_, (i32, Option<String>)>(
                        "SELECT pg_backend_pid(), pg_catalog.pg_current_xact_id_if_assigned()::text",
                    )
                    .fetch_one(sql.executor())
                    .await
                })
                .await
        },
    ))
    .await;
    let (fresh_pid, xid) = result?;
    assert!(xid.is_some());
    assert_breakdown(
        "fresh run_atomic_profiled_in",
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
    assert_reused(database, fresh_pid).await?;

    let (result, queries) = record_queries(run_atomic_profiled_with_in(
        database,
        context,
        "count.fresh.with",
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
        "fresh run_atomic_profiled_with_in",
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

    let (result, queries) = record_queries(run_atomic_profiled_fail_fast_with_in(
        database,
        context,
        "count.fresh.fast",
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
        "fresh run_atomic_profiled_fail_fast_with_in",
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

async fn check_idle_runner(
    database: &PgProfiledPool,
    observer: &mut sqlx::PgConnection,
    context: &OperationContext,
    key: i64,
    kind: ProfileKind,
) -> Result {
    let idle_pid = seed_contaminated_idle(database, observer, key, kind).await?;
    let (result, queries) = record_queries(run_atomic_profiled_in(
        database,
        context,
        "count.idle.in",
        async |scope| {
            scope
                .application(async |sql| {
                    sqlx::query_as::<
                        _,
                        (
                            i32,
                            Option<String>,
                            Option<String>,
                            String,
                            Option<String>,
                            bool,
                        ),
                    >(
                        "SELECT pg_backend_pid(), \
                                pg_catalog.pg_current_xact_id_if_assigned()::text, \
                                to_regclass('pg_temp.atomic_idle_temp')::text, \
                                current_schema()::text, \
                                current_setting('app.tenant', true), \
                                NOT EXISTS (SELECT 1 FROM pg_catalog.pg_locks \
                                            WHERE locktype = 'advisory' AND pid = pg_backend_pid())",
                    )
                    .fetch_one(sql.executor())
                    .await
                })
                .await
        },
    ))
    .await;
    let (used_pid, xid, temp, schema, tenant, advisory_cleared) = result?;
    assert_eq!(used_pid, idle_pid);
    assert!(xid.is_some());
    assert_eq!(temp, None);
    assert_eq!(schema, "public");
    assert!(
        advisory_cleared,
        "after_release must release advisory lock before atomic work starts"
    );
    if kind == ProfileKind::WithSetting {
        assert_eq!(tenant.as_deref(), Some("expected"));
    }
    let revalidates = usize::from(kind == ProfileKind::WithSetting);
    assert_breakdown(
        "idle run_atomic_profiled_in",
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
    let (result, queries) =
        record_queries(
            database.run_atomic_sql_in(context, "count.idle.sql", async |sql| {
                sqlx::query_as::<_, (i32, Option<String>)>(
                    "SELECT pg_backend_pid(), pg_catalog.pg_current_xact_id_if_assigned()::text",
                )
                .fetch_one(sql.executor())
                .await
            }),
        )
        .await;
    let (one_scope_pid, xid) = result?;
    assert_eq!(one_scope_pid, idle_pid);
    assert!(xid.is_some());
    assert_breakdown(
        "idle run_atomic_sql_in",
        &queries,
        Expected {
            total: 4,
            resets: 0,
            applies: 0,
            revalidates,
            validations: 2,
            releases: 1,
        },
    );
    let unlocked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(&mut *observer)
        .await?;
    require!(unlocked, "after_release must release advisory lock")?;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *observer)
        .await?;
    assert_reused(database, used_pid).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_pool_atomic_trims_fresh_reset_and_commit_validation() -> Result {
    let mut fixture = fixture().await?;
    let body = async {
        let options = fixture.pool.connect_options().as_ref().clone();
        let login = options.get_username().to_owned();
        let context = OperationOwner::new(Duration::from_secs(10))?.into_context();

        for (offset, kind) in [ProfileKind::Plain, ProfileKind::WithSetting]
            .into_iter()
            .enumerate()
        {
            let mut profile = PgSessionProfile::new(
                &login,
                &login,
                vec!["public".into()],
                PgSessionTimeouts::disabled(),
            )?;
            if kind == ProfileKind::WithSetting {
                profile = profile.with_setting("app.tenant", "expected")?;
            }
            let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
                options.clone(),
                profile,
                PgPoolOptions::new().max_connections(1).min_connections(0),
            )?;
            let key = fixture.key + 1 + i64::try_from(offset).unwrap();
            let check = async {
                check_fresh_runners(&database, &context).await?;
                check_idle_runner(&database, &mut fixture.observer, &context, key, kind).await
            }
            .await;
            combine(check, bounded(database.pool().close()).await)?;
        }
        Ok(())
    }
    .await;
    fixture.finish(body).await
}
