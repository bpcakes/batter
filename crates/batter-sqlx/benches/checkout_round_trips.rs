//! Wire round-trip and latency benchmark for profiled PostgreSQL checkouts.
#![allow(clippy::unwrap_used, reason = "benchmark setup panics on failure")]
#![allow(
    clippy::missing_assert_message,
    reason = "benchmark smoke checks locate failures"
)]

#[path = "checkout_round_trips/proxy.rs"]
mod proxy;

use batter_core::operation::{OperationContext, OperationOwner};
use batter_sqlx::{
    PgFailurePolicy, PgProfiledPool, PgQueryHandle, PgReadOnlySnapshot, PgScopeFailure,
    PgScopeLoss, PgScopeRolledBack, PgSessionProfile, PgSessionTimeouts, PgTransactionError,
};
use proxy::{Direction, FrameParser, Snapshot, WireCounters, start_proxy};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use std::{
    str::FromStr,
    time::{Duration, Instant},
};

const WARMUP: usize = 10;
const SAMPLES: usize = 50;

#[derive(Clone, Copy, Eq, PartialEq)]
enum WaitMode {
    WaitIdle,
    Retiring,
}

#[derive(Debug)]
struct BenchError;

impl From<sqlx::Error> for BenchError {
    fn from(_: sqlx::Error) -> Self {
        Self
    }
}

impl From<PgScopeRolledBack> for BenchError {
    fn from(_: PgScopeRolledBack) -> Self {
        Self
    }
}

struct BenchPolicy;

impl<T> PgFailurePolicy<T> for BenchPolicy {
    type Error = BenchError;
    fn begin_failed(&self, _: PgTransactionError) -> BenchError {
        BenchError
    }
    fn scope_lost(&self, _: PgScopeFailure<BenchError>) -> BenchError {
        BenchError
    }
    fn commit_unconfirmed(&self, _: T, _: PgTransactionError) -> BenchError {
        BenchError
    }
    fn rollback_unconfirmed(&self, _: BenchError, _: PgTransactionError) -> BenchError {
        BenchError
    }
    fn scope_lost_after_body(&self, _: Result<T, BenchError>, _: PgScopeLoss) -> BenchError {
        BenchError
    }
}

async fn wait_idle(database: &PgProfiledPool) {
    while database.pool().num_idle() != 1 {
        tokio::task::yield_now().await;
    }
}

fn percentile(sorted: &[Duration], numerator: usize, denominator: usize) -> f64 {
    let index = (sorted.len() * numerator / denominator).min(sorted.len() - 1);
    sorted[index].as_secs_f64() * 1000.0
}

async fn measure_case<F, Fut>(
    label: &str,
    database: &PgProfiledPool,
    counters: &WireCounters,
    wait_mode: WaitMode,
    mut run: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    for _ in 0..WARMUP {
        run().await;
        if wait_mode == WaitMode::WaitIdle {
            wait_idle(database).await;
        }
    }
    let mut durations = Vec::with_capacity(SAMPLES);
    let mut fg_total = Snapshot::default();
    let mut all_total = Snapshot::default();
    for _ in 0..SAMPLES {
        let before = counters.snapshot();
        let started = Instant::now();
        run().await;
        let elapsed = started.elapsed();
        let after_fg = counters.snapshot();
        if wait_mode == WaitMode::WaitIdle {
            wait_idle(database).await;
        }
        let after_all = counters.snapshot();
        durations.push(elapsed);
        fg_total.ready_for_query += after_fg.delta(before).ready_for_query;
        all_total.add_assign(after_all.delta(before));
    }
    durations.sort_unstable();
    let n = SAMPLES as u64;
    let total_rt = all_total.ready_for_query / n;
    let fg_rt = fg_total.ready_for_query / n;
    let bg_rt = total_rt - fg_rt;
    println!(
        "| {label} | {fg_rt} | {bg_rt} | {total_rt} | {} | {} | {} | {} | {:.3} ms | {:.3} ms |",
        all_total.simple_queries / n,
        all_total.parses / n,
        all_total.binds / n,
        all_total.bare_pings / n,
        percentile(&durations, 1, 2),
        percentile(&durations, 95, 100),
    );
}

async fn atomic_one(db: &PgProfiledPool, ctx: &OperationContext, expected: i64) {
    let value: i64 = db
        .run_atomic_in(ctx, "bench.atomic", async |scope| {
            scope
                .application(async |sql| {
                    sqlx::query_scalar::<_, i64>("SELECT $1::bigint")
                        .bind(expected)
                        .fetch_one(sql.executor())
                        .await
                })
                .await
        })
        .await
        .unwrap();
    assert_eq!(value, expected);
}

async fn fast_one(db: &PgProfiledPool, ctx: &OperationContext, expected: i64) {
    let value: i64 = db
        .run_atomic_fail_fast_with_in(ctx, "bench.fast", &BenchPolicy, async |mut scope| {
            scope
                .sql(async |sql| {
                    Ok(sqlx::query_scalar::<_, i64>("SELECT $1::bigint")
                        .bind(expected)
                        .fetch_one(sql.executor())
                        .await?)
                })
                .await
        })
        .await
        .unwrap();
    assert_eq!(value, expected);
}

async fn query_one(db: &PgProfiledPool, ctx: &OperationContext, expected: i64) {
    let queries = PgQueryHandle::within(
        db.pool(),
        ctx,
        Duration::from_secs(5),
        "bench.query",
        std::convert::identity,
    )
    .unwrap();
    let value: i64 = queries
        .fetch_one(sqlx::query_scalar::<_, i64>("SELECT $1::bigint").bind(expected))
        .await
        .unwrap();
    assert_eq!(value, expected);
}

async fn snapshot_one(db: &PgProfiledPool, expected: i64) {
    let value: i64 = PgReadOnlySnapshot::inspect_profiled(db.pool(), db.profile(), async |sql| {
        sqlx::query_scalar::<_, i64>("SELECT $1::bigint")
            .bind(expected)
            .fetch_one(sql.executor())
            .await
    })
    .await
    .unwrap();
    assert_eq!(value, expected);
}

async fn run_profile_suite(
    profile_label: &str,
    database: &PgProfiledPool,
    context: &OperationContext,
    counters: &WireCounters,
) {
    measure_case(
        &format!("run_atomic_in ({profile_label})"),
        database,
        counters,
        WaitMode::WaitIdle,
        || atomic_one(database, context, 42),
    )
    .await;
    measure_case(
        &format!("run_atomic_fail_fast_with_in ({profile_label})"),
        database,
        counters,
        WaitMode::WaitIdle,
        || fast_one(database, context, 42),
    )
    .await;
    measure_case(
        &format!("PgQueryHandle::fetch_one ({profile_label})"),
        database,
        counters,
        WaitMode::WaitIdle,
        || query_one(database, context, 42),
    )
    .await;
    measure_case(
        &format!("PgReadOnlySnapshot::inspect_profiled ({profile_label})"),
        database,
        counters,
        WaitMode::Retiring,
        || snapshot_one(database, 42),
    )
    .await;
}

async fn run_page_mix(
    database: &PgProfiledPool,
    context: &OperationContext,
    counters: &WireCounters,
) {
    measure_case(
        "36-checkout page mix (12 atomic + 12 fast + 12 query)",
        database,
        counters,
        WaitMode::WaitIdle,
        || async {
            for _ in 0..12 {
                atomic_one(database, context, 1).await;
                wait_idle(database).await;
                fast_one(database, context, 2).await;
                wait_idle(database).await;
                query_one(database, context, 3).await;
                wait_idle(database).await;
            }
        },
    )
    .await;
}

async fn run_benchmarks() {
    let url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must be set when running checkout_round_trips --bench");
    let raw = PgConnectOptions::from_str(&url).unwrap();
    let upstream = format!("{}:{}", raw.get_host(), raw.get_port());
    let (proxy_addr, counters) = start_proxy(upstream).await;
    let options = raw
        .host("127.0.0.1")
        .port(proxy_addr.port())
        .ssl_mode(PgSslMode::Disable);
    let timeouts = PgSessionTimeouts::new(
        Duration::from_secs(30),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(60),
    )
    .unwrap();
    let owner = OperationOwner::new(Duration::from_secs(60)).unwrap();
    let context = owner.context().clone();

    println!("| case | fg RTs | bg RTs | total RTs | Q | Parse | Bind | Ping | median | p95 |");
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");

    for (profile_label, with_custom) in [("app_name", false), ("app_name+custom", true)] {
        let mut profile = PgSessionProfile::for_connect_options(
            &options,
            options.get_username(),
            vec!["public".into()],
            timeouts,
        )
        .unwrap()
        .with_application_name("bench-service")
        .unwrap();
        if with_custom {
            profile = profile.with_setting("app.tenant", "tenant-bench").unwrap();
        }
        let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
            options.clone(),
            profile,
            PgPoolOptions::new().max_connections(1),
        )
        .unwrap();
        drop(database.pool().acquire().await.unwrap());
        wait_idle(&database).await;
        run_profile_suite(profile_label, &database, &context, &counters).await;
        if !with_custom {
            run_page_mix(&database, &context, &counters).await;
        }
        database.pool().close().await;
    }
}

fn smoke() {
    let counters = WireCounters::default();
    let (mut client, mut server) = (
        FrameParser::new(Direction::Client),
        FrameParser::new(Direction::Server),
    );
    client.feed_client(&[0, 0, 0, 8, 0, 3, 0, 0], &counters);
    client.feed_client(b"Q\0\0\0\rSELECT 1\0S\0\0\0\x04", &counters);
    server.feed_server(b"Z\0\0\0\x05IZ\0\0\0\x05I", &counters);
    let snap = counters.snapshot();
    assert_eq!(
        (snap.simple_queries, snap.bare_pings, snap.ready_for_query),
        (1, 1, 2)
    );
}

fn main() {
    if !std::env::args().any(|argument| argument == "--bench") {
        smoke();
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_benchmarks());
}
