use super::{
    cases,
    fixture::Fixture,
    resource::{DropEvent, wait_on_test_clock},
};
use crate::{
    capture::Capture,
    http_process::{EXERCISE, STARTUP, TEARDOWN},
};
use batter_core::lifecycle::SharedShutdownReport;
use std::sync::Arc;
use tokio::time::{Instant, timeout_at};

pub async fn run(case: &str, capture: Arc<Capture>) {
    let startup_deadline = Instant::now() + STARTUP;
    let (fixture, running) = timeout_at(startup_deadline, Fixture::start(case))
        .await
        .expect("fixture construction deadline; no running owner returned");
    let status = fixture.handle.status();
    let startup = timeout_at(startup_deadline, status.wait_ready());
    let startup = if case == "startup_timeout" {
        wait_on_test_clock(startup_deadline, startup).await
    } else {
        startup.await
    };
    let ready = matches!(startup, Ok(Ok(())));
    let exercise = if ready {
        let observed = fixture.clone();
        let name = case.to_owned();
        let capture = capture.clone();
        Some(
            tokio::spawn(async move {
                let deadline = Instant::now() + EXERCISE;
                timeout_at(
                    deadline,
                    cases::exercise(&name, &observed, &capture, deadline),
                )
                .await
            })
            .await,
        )
    } else {
        None
    };

    if matches!(exercise, Some(Ok(Ok(())))) {
        fixture.events.record("exercise-complete");
    }
    fixture.release_handler.notify_one();
    fixture.release_body.notify_one();
    fixture.release_graceful.notify_one();
    fixture.handle.request();
    let teardown_deadline = Instant::now() + TEARDOWN;
    let delayed = super::limits::delayed_report(case);
    if delayed {
        // The client has seen EOF. Reconciliation takes ownership of the clock again below.
        tokio::time::pause();
    }
    let report = timeout_at(teardown_deadline, running.wait()).await;
    if delayed {
        tokio::time::resume();
    }
    let reconciliation = if let Ok(Ok(report)) = &report {
        fixture.events.record("terminal-report");
        let report = report.clone();
        let observed = fixture.clone();
        let name = case.to_owned();
        Some(
            tokio::spawn(async move {
                timeout_at(
                    teardown_deadline,
                    reconcile(
                        &name,
                        &observed,
                        &report,
                        teardown_deadline,
                        if ready {
                            ExpectedReadiness::Ready
                        } else {
                            ExpectedReadiness::Unready
                        },
                    ),
                )
                .await
            })
            .await,
        )
    } else {
        None
    };
    assert!(
        ready
            && matches!(exercise, Some(Ok(Ok(()))))
            && matches!(report, Ok(Ok(_)))
            && matches!(reconciliation, Some(Ok(Ok(())))),
        "startup={startup:?}; exercise={exercise:?}; report={report:?}; reconciliation={reconciliation:?}; events: {:?}; interrupted waits: {:?}; trace: {}",
        fixture.events.snapshot(),
        fixture.events.diagnostics(),
        capture.text(),
    );
}

async fn reconcile(
    case: &str,
    fixture: &Fixture,
    report: &SharedShutdownReport,
    deadline: Instant,
    ready: ExpectedReadiness,
) {
    let ready = ready == ExpectedReadiness::Ready;
    if !ready {
        assert!(report.is_success(), "{report:?}");
        assert_eq!(fixture.events.count("finalizer"), 1);
        return;
    }
    cases::check_shutdown(case, fixture, report);
    if matches!(
        case,
        "missing_reconciliation_event" | "delayed_missing_reconciliation_event"
    ) {
        let _drop = DropEvent(fixture.events.clone(), "reconciliation-resource-drop");
        wait_on_test_clock(deadline, fixture.events.wait("never-reconciled")).await;
    }
    if case == "slow_failure" {
        let _drop = DropEvent(fixture.events.clone(), "teardown-resource-drop");
        wait_on_test_clock(deadline, std::future::pending::<()>()).await;
    }
    if fixture.events.count("body-pending") > 0 {
        fixture.events.wait("body-drop").await;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExpectedReadiness {
    Ready,
    Unready,
}
