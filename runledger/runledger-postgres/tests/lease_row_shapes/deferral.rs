//! Only a reported deferral grants an expired row a retry interval.
use chrono::{DateTime, TimeDelta, Utc};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};

use super::{
    capture::{Cell, Pair},
    cells::{BatchLimit, EntryPoint, Factor, base_spec},
    domain::AttemptRowClass,
    invoke::{self, CallOutcome, Invocation, ReapSummary},
    observe,
    report::CellRole,
    seed, support,
};

#[tokio::test]
#[ignore = "live PostgreSQL lease verification"]
async fn reported_deferral_holds_until_its_persisted_deadline() {
    let (pool, database) = setup_ephemeral_pool("reported_deferral", 4).await;
    let task_pool = pool.clone();
    let outcome = tokio::spawn(async move {
        support::register_test_job_definition(&task_pool, seed::JOB_TYPE).await;
        let observer = observe::Observer::new(&task_pool).await;
        for delay_ms in [1_000, 5_000, 15_000] {
            seed::reset(&task_pool).await;
            if observe_retry_interval(&observer, delay_ms).await {
                return;
            }
        }
        panic!("test scheduling crossed all three database retry windows");
    })
    .await;
    teardown_ephemeral_pool(pool, database).await;
    if let Err(error) = outcome {
        std::panic::resume_unwind(error.into_panic());
    }
}

/// Returns false only when the clock samples cannot establish a pre-deadline pass.
async fn observe_retry_interval(observer: &observe::Observer<'_>, delay_ms: i32) -> bool {
    let entry = EntryPoint::Reaper(BatchLimit::Sixteen);
    let rows = seed::CellRows::for_cell(entry, 1);
    let spec = Factor::AttemptRow(AttemptRowClass::Absent).apply(base_spec(entry));
    assert!(matches!(
        seed::seed(observer.pool, entry, &spec, rows).await,
        seed::SeedOutcome::Seeded
    ));
    let seed::CellRows::Batch { odd, healthy } = rows else {
        unreachable!()
    };

    let cell = Cell {
        entry,
        spec,
        rows,
        role: CellRole::Probe,
    };
    let before = Pair::read(observer, odd, healthy).await;
    let (first, deferred) = checked_pass(observer, cell, &before, delay_ms).await;
    assert!(matches!(first.reaped.as_slice(), [row] if row.id == healthy));
    assert!(matches!(first.deferred.as_slice(), [row] if row.job_id == odd));
    let due = retry_deadline(&before, &deferred, delay_ms);

    let (waiting, after_waiting) = checked_pass(observer, cell, &deferred, delay_ms).await;
    assert!(waiting.reaped.is_empty());
    let retry_at = match waiting.deferred.as_slice() {
        [] => None,
        [row] if row.job_id == odd => {
            // The reaper selected the row at transaction start. A later
            // deferral statement cannot justify an early selection.
            Some(
                after_waiting
                    .odd
                    .snapshot
                    .queue_timestamp("updated_at")
                    .expect("transaction start"),
            )
        }
        other => panic!("unexpected waiting-pass deferrals: {other:?}"),
    };
    if waiting_window(
        sampled_at(&deferred),
        sampled_at(&after_waiting),
        due,
        retry_at,
    )
    .expect("waiting pass must honor the previous retry deadline")
        == WaitingWindow::Crossed
    {
        return false;
    }

    verify_due_pass(observer, cell, delay_ms, due, &after_waiting).await;
    true
}

async fn verify_due_pass(
    observer: &observe::Observer<'_>,
    cell: Cell,
    delay_ms: i32,
    due: DateTime<Utc>,
    after_waiting: &Pair,
) {
    let seed::CellRows::Batch { odd, healthy } = cell.rows else {
        unreachable!("retry fixture")
    };
    sqlx::query("SELECT pg_sleep(GREATEST(0, EXTRACT(EPOCH FROM ($1::timestamptz - clock_timestamp())))::double precision)")
        .bind(due).execute(observer.pool).await.expect("wait for the database retry deadline");
    let due_before = Pair::read(observer, odd, healthy).await;
    assert!(sampled_at(&due_before) >= due);
    for (waiting, due) in [
        (&after_waiting.odd, &due_before.odd),
        (&after_waiting.healthy, &due_before.healthy),
    ] {
        assert_eq!(
            observe::delta(&waiting.snapshot, &due.snapshot),
            observe::RowDelta::Unchanged
        );
    }
    let (retried, after_retry) = checked_pass(observer, cell, &due_before, delay_ms).await;
    assert!(retried.reaped.is_empty());
    assert!(matches!(retried.deferred.as_slice(), [row] if row.job_id == odd));
    assert!(retry_deadline(&due_before, &after_retry, delay_ms) > due);
}

/// Use the matrix's one-call oracle for both jobs at every retry boundary.
async fn checked_pass(
    observer: &observe::Observer<'_>,
    cell: Cell,
    before: &Pair,
    delay_ms: i32,
) -> (ReapSummary, Pair) {
    let seed::CellRows::Batch { odd, healthy } = cell.rows else {
        unreachable!("retry fixture")
    };
    // This fixture's queue is well formed throughout: only its attempt row
    // is absent. Read the queue even at the independent post-sleep boundary.
    assert!(cell.spec.expects_read(&before.odd.read));
    assert!(matches!(
        before.healthy.read,
        observe::ReadBack::Decodes { .. }
    ));
    let result = invoke::reap_once(observer.pool, BatchLimit::Sixteen, delay_ms).await;
    let after = Pair::read(observer, odd, healthy).await;
    assert!(cell.spec.expects_read(&after.odd.read));
    assert!(matches!(
        after.healthy.read,
        observe::ReadBack::Decodes { .. }
    ));
    let CallOutcome::Returned(summary) = &result else {
        panic!("reaper call failed: {result:?}")
    };
    assert!(summary.consistent());
    assert!(
        summary
            .reaped
            .iter()
            .map(|r| r.id)
            .chain(summary.deferred.iter().map(|r| r.job_id))
            .all(|id| id == odd || id == healthy)
    );
    let summary = summary.clone();
    let call = Invocation::Reaper {
        calls: vec![result],
        retry_delay_ms: delay_ms,
    };
    let mut violations = Vec::new();
    cell.check_pass(before, &after, &call, &mut violations);
    assert!(violations.is_empty(), "reaper pass: {violations:?}");
    (summary, after)
}

fn sampled_at(pair: &Pair) -> DateTime<Utc> {
    match &pair.odd.snapshot {
        observe::Snapshot::Present { sampled_at, .. } => *sampled_at,
        observe::Snapshot::Missing => panic!("deferred lease disappeared"),
    }
}

fn retry_deadline(before: &Pair, after: &Pair, delay_ms: i32) -> DateTime<Utc> {
    observe::persisted_deadline(
        &before.odd.snapshot,
        &after.odd.snapshot,
        observe::Deadline::ReaperDeferral,
        TimeDelta::milliseconds(i64::from(delay_ms)),
    )
    .expect("finite reported retry")
}

#[derive(Debug, Eq, PartialEq)]
enum WaitingWindow {
    BeforeDeadline,
    Crossed,
}

/// A reported retry retains its selection time even when read-back is late.
/// A pass with no write needs both clock samples for classification.
fn waiting_window(
    before: DateTime<Utc>,
    after: DateTime<Utc>,
    due: DateTime<Utc>,
    retry_at: Option<DateTime<Utc>>,
) -> Result<WaitingWindow, &'static str> {
    match retry_at {
        Some(at) if at < due => Err("retry selected before the granted deadline"),
        Some(_) => Ok(WaitingWindow::Crossed),
        None if before >= due => {
            Err("a pass started after the deadline without reporting the lease")
        }
        None if after < due => Ok(WaitingWindow::BeforeDeadline),
        None => Ok(WaitingWindow::Crossed),
    }
}

#[test]
fn a_late_sample_cannot_hide_an_early_retry() {
    let due = DateTime::UNIX_EPOCH;
    let before = due - TimeDelta::milliseconds(100);
    let after = due + TimeDelta::milliseconds(100);
    assert!(waiting_window(before, after, due, Some(before)).is_err());
    assert!(waiting_window(due, after, due, None).is_err());
    assert_eq!(
        waiting_window(before, after, due, Some(due)),
        Ok(WaitingWindow::Crossed)
    );
    assert_eq!(
        waiting_window(before, before, due, None),
        Ok(WaitingWindow::BeforeDeadline)
    );
}
