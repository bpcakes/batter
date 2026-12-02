//! Native libtest fixtures share the workspace's parent-death and deadline guards.
#![allow(dead_code, reason = "this suite uses part of the shared Unix fixture")]
#![allow(clippy::unwrap_used, reason = "fixture failures fail the test")]

// Bundled from test-support/process for cargo package. The workspace asset check
// keeps these private copies in sync with the shared fixtures.
mod capture;
mod evidence;
mod launch;
mod timing;
mod watchdog;

pub(crate) fn child_scenario(test: &str) -> Option<String> {
    launch::scenario_for(&launch::child_args(test))
}

pub(crate) fn completed() {
    // libtest can print the test name before the first byte of child output.
    println!("\nbatter-fixture:assertions-complete");
}

pub(crate) fn run_case(test: &str, case: &str) {
    let run = watchdog::ChildRun::run_test_case(
        test,
        case,
        timing::WaitPolicy::ExitAfter(launch::EMERGENCY_LIMIT),
    );
    run.validate(
        watchdog::ExpectedExit::Success,
        &["assertions-complete"],
        &[],
    )
    .expect("child must finish its assertions and exit successfully");
}
