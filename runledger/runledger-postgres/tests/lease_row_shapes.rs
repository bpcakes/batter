//! Bounded-exhaustive lease row-shape verification harness.
//!
//! Writes persisted `job_queue` rows directly with SQL, as a non-library
//! writer could, runs the real claim, reaper, unstarted-claim release and
//! heartbeat entry points against PostgreSQL 18, and applies one oracle to
//! every cell. Each cell replaces exactly one factor of the entry point's valid
//! base row (or one labelled pair). Batch cells also carry one healthy
//! companion that must make progress. Every violation is collected and
//! compared with the checked-in `lease_row_shapes/known_violations.txt`
//! baseline (known findings at commit d5a44143): the test passes only when the
//! two sets are equal, so a pass means "no new findings", not "no findings".
//!
//! Run with
//! `cargo test -p runledger-postgres --test lease_row_shapes -- --ignored --nocapture`.

use std::time::Instant;

use runledger_postgres::DbPool;
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};

#[path = "lease_row_shapes/baseline.rs"]
mod baseline;
#[path = "lease_row_shapes/cells.rs"]
mod cells;
#[path = "lease_row_shapes/controls.rs"]
mod controls;
#[path = "lease_row_shapes/describe.rs"]
mod describe;
#[path = "lease_row_shapes/domain.rs"]
mod domain;
#[path = "lease_row_shapes/invoke.rs"]
mod invoke;
#[path = "lease_row_shapes/observe.rs"]
mod observe;
#[path = "lease_row_shapes/oracle.rs"]
mod oracle;
#[path = "lease_row_shapes/oracle_tests.rs"]
mod oracle_tests;
#[path = "lease_row_shapes/report.rs"]
mod report;
#[path = "lease_row_shapes/seed.rs"]
mod seed;
mod support;

use baseline::BaselineComparison;
use cells::{EntryPoint, Factor, RowSpec, base_spec, factors_for};
use describe::{describe_invocation, describe_reporting};
use oracle::{Evidence, evaluate};
use report::{CellOutcome, CellRecord, CellRole, Summary};
use seed::{CellRows, SeedOutcome};

async fn observe(
    pool: &DbPool,
    entry: EntryPoint,
    spec: RowSpec,
    rows: CellRows,
    role: CellRole,
) -> CellOutcome {
    let odd = rows.odd();
    let before = observe::snapshot(pool, odd).await;
    let pre = observe::read_back(pool, odd).await;
    let invocation = invoke::invoke(pool, entry, rows, spec.attempt).await;
    let after = observe::snapshot(pool, odd).await;
    let post = observe::read_back(pool, odd).await;
    let delta = observe::delta(&before, &after);
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows,
        invocation: &invocation,
        pre: &pre,
        delta: &delta,
        post: &post,
    };
    let (verdict, reporting) = evaluate(&evidence);
    let verdict = match role {
        CellRole::Control => controls::check(verdict, &evidence, &after),
        CellRole::Probe => verdict,
    };
    let observed = format!(
        "pre={} | {} | {} | {} | post={}",
        pre.describe(),
        describe_invocation(&invocation, rows),
        describe_reporting(&reporting),
        delta.describe(),
        post.describe(),
    );
    CellOutcome::Evaluated { verdict, observed }
}

async fn run_cell(pool: &DbPool, entry: EntryPoint, factor: Factor, index: u128) -> CellRecord {
    seed::reset(pool).await;
    let base = base_spec(entry);
    let spec = factor.apply(base);
    let role = if spec == base {
        CellRole::Control
    } else {
        CellRole::Probe
    };
    let rows = CellRows::for_cell(entry, index);
    let outcome = match seed::seed(pool, entry, &spec, rows).await {
        SeedOutcome::Unrepresentable {
            sqlstate,
            constraint,
        } => CellOutcome::Unrepresentable {
            sqlstate,
            constraint,
        },
        SeedOutcome::Seeded => Box::pin(observe(pool, entry, spec, rows, role)).await,
    };
    CellRecord {
        entry,
        factor,
        role,
        outcome,
    }
}

#[tokio::test]
#[ignore = "lease row-shape verification harness; run via the lease-handoff verify skill"]
async fn lease_entry_points_handle_every_persisted_row_shape() {
    let started = Instant::now();
    let (pool, database) = setup_ephemeral_pool("lease_row_shapes", 4).await;
    let version: String = sqlx::query_scalar("SHOW server_version")
        .fetch_one(&pool)
        .await
        .expect("read PostgreSQL server version");
    println!("lease row shapes on PostgreSQL {version}");
    support::register_test_job_definition(&pool, seed::JOB_TYPE).await;

    let mut summary = Summary::default();
    let mut index: u128 = 1;
    for entry in EntryPoint::ALL {
        for factor in factors_for(entry) {
            let cell = Box::pin(run_cell(&pool, entry, factor, index)).await;
            println!("{}", cell.line());
            summary.record(cell);
            index += 1;
        }
    }
    seed::reset(&pool).await;
    teardown_ephemeral_pool(pool, database).await;

    summary.print();
    println!("elapsed: {:.1?}", started.elapsed());
    assert!(
        summary.failed_controls.is_empty(),
        "{} valid control cell(s) failed to seed or complete the expected transition; see FAILED CONTROLS",
        summary.failed_controls.len()
    );
    match baseline::compare(&summary.violation_lines) {
        comparison @ BaselineComparison::Matches { .. } => comparison.print(),
        comparison @ BaselineComparison::Differs { .. } => {
            comparison.print();
            panic!(
                "lease row-shape violations differ from lease_row_shapes/known_violations.txt; \
                 see BASELINE NEW and BASELINE FIXED above"
            );
        }
    }
}
