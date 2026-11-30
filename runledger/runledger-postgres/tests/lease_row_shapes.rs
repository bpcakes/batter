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

use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};

#[path = "lease_row_shapes/artifacts.rs"]
mod artifacts;
#[path = "lease_row_shapes/baseline.rs"]
mod baseline;
#[path = "lease_row_shapes/batch.rs"]
mod batch;
#[path = "lease_row_shapes/capture.rs"]
mod capture;
#[path = "lease_row_shapes/cells.rs"]
mod cells;
#[path = "lease_row_shapes/controls.rs"]
mod controls;
#[path = "lease_row_shapes/deferral.rs"]
mod deferral;
#[path = "lease_row_shapes/describe.rs"]
mod describe;
#[path = "lease_row_shapes/diagnostic.rs"]
mod diagnostic;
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
#[path = "lease_row_shapes/queue_write.rs"]
mod queue_write;
#[path = "lease_row_shapes/report.rs"]
mod report;
#[path = "lease_row_shapes/seed.rs"]
mod seed;
#[path = "lease_row_shapes/shape.rs"]
mod shape;
mod support;
#[path = "lease_row_shapes/transitions.rs"]
mod transitions;

use baseline::BaselineComparison;
use cells::{EntryPoint, Factor, base_spec, factors_for};
use report::{CellOutcome, CellRecord, CellRole, Summary};
use seed::{CellRows, SeedOutcome};

async fn run_cell(
    observer: &observe::Observer<'_>,
    entry: EntryPoint,
    factor: Factor,
    index: u128,
) -> CellRecord {
    let pool = observer.pool;
    seed::reset(pool).await;
    let base = base_spec(entry);
    let spec = factor.apply(base);
    let role = if spec == base {
        CellRole::Control
    } else {
        CellRole::Probe
    };
    let rows = CellRows::for_factor(entry, index, factor);
    let outcome = match seed::seed(pool, entry, &spec, rows).await {
        SeedOutcome::Unrepresentable {
            sqlstate,
            constraint,
        } => CellOutcome::Unrepresentable {
            sqlstate,
            constraint,
        },
        SeedOutcome::Seeded => {
            Box::pin(
                capture::Cell {
                    entry,
                    spec,
                    rows,
                    role,
                }
                .run(observer),
            )
            .await
        }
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

    let observer = observe::Observer::new(&pool).await;
    observe::verify_enqueue_request_nulls(&observer).await;
    let mut summary = Summary::default();
    let mut index: u128 = 1;
    for entry in EntryPoint::ALL {
        for factor in factors_for(entry) {
            let cell = Box::pin(run_cell(&observer, entry, factor, index)).await;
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
