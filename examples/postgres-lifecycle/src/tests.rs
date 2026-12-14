use super::*;
use batter::{
    lifecycle::ShutdownFailure,
    startup::{InitializationError, StartupCause, StartupError, StartupFailure},
};

async fn complete_startup(
    supervisor: Supervisor,
    result: Result<(), BoxError>,
) -> Result<(), BoxError> {
    let startup = Startup::scoped(
        supervisor,
        batter::operation::OperationOwner::new(Duration::from_secs(15))
            .unwrap()
            .into_context(),
        support::cleanup_budget(),
        move |_| Box::pin(async move { process_result(result) }),
    );
    serve(startup).await
}

async fn owned_startup<F>(supervisor: Supervisor, initialize: F) -> Result<(), BoxError>
where
    F: for<'a> FnOnce(&'a mut ProtectedStartupScope) -> StartupFuture<'a, ProcessFailure>
        + Send
        + 'static,
{
    let startup = Startup::scoped(
        supervisor,
        batter::operation::OperationOwner::new(Duration::from_secs(15))
            .unwrap()
            .into_context(),
        support::cleanup_budget(),
        initialize,
    );
    serve(startup).await
}

fn startup_failure(error: &BoxError) -> &StartupFailure<InitializationError<ProcessFailure>> {
    match error
        .downcast_ref::<StartupError<InitializationError<ProcessFailure>>>()
        .unwrap()
    {
        StartupError::Failed(failure) => failure,
        StartupError::Coordinator(_) => panic!("expected startup report"),
    }
}
fn application_cause(failure: &StartupFailure<InitializationError<ProcessFailure>>) -> &BoxError {
    match &failure.cause {
        StartupCause::Failed(InitializationError::Application(error)) => &error.cause,
        _ => panic!("expected application failure"),
    }
}
fn shutdown_report(failure: &ShutdownFailure) -> &batter::lifecycle::SharedShutdownReport {
    match failure {
        ShutdownFailure::Report(report) => report,
        ShutdownFailure::Coordinator(_) => panic!("expected shutdown report"),
    }
}
use batter::{cleanup::CleanupOutcome, lifecycle::TaskOutcome};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
    process::{Command, Stdio},
    thread,
    time::Instant,
};

#[path = "tests/errors.rs"]
mod errors;

#[path = "tests/live.rs"]
mod live;

fn supervisor(task_failure: ComponentResult) -> Supervisor {
    let task_failure = task_failure == ComponentResult::Failure;
    let mut supervisor = Supervisor::new(support::shutdown_budget());
    let handle = supervisor.handle();
    supervisor
        .register("component", move |startup| async move {
            let _shutdown = startup.acknowledge_started();
            if task_failure {
                Err(std::io::Error::other("task-credential-marker").into())
            } else {
                handle.request();
                Ok(_shutdown.stopped())
            }
        })
        .unwrap();
    supervisor
}

fn assert_exit(result: Result<(), BoxError>, expected: ExitCode) {
    let mut output = Vec::new();
    assert_eq!(report_exit(result, &mut output), expected);
    if expected == ExitCode::SUCCESS {
        assert!(output.is_empty());
    } else {
        assert_eq!(output, b"Error: process failed\n");
    }
}

#[tokio::test]
async fn success_awaits_cleanup_before_returning_exit_success() {
    let mut supervisor = supervisor(ComponentResult::Success);
    let closed = Arc::new(AtomicBool::new(false));
    let flag = closed.clone();
    supervisor
        .on_cleanup("resource", move || async move {
            flag.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
    let result = complete_startup(supervisor, Ok(())).await;
    assert!(closed.load(Ordering::SeqCst));
    assert_exit(result, ExitCode::SUCCESS);
}

#[tokio::test]
async fn startup_failure_retains_cause_and_failed_cleanup_before_exit() {
    let mut supervisor = supervisor(ComponentResult::Success);
    supervisor
        .on_cleanup("resource", || async {
            Err(std::io::Error::other("cleanup-credential-marker").into())
        })
        .unwrap();
    let result = complete_startup(
        supervisor,
        Err(std::io::Error::other("startup-credential-marker").into()),
    )
    .await;
    let failure = startup_failure(result.as_ref().unwrap_err());
    assert_eq!(
        application_cause(failure)
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .to_string(),
        "startup-credential-marker"
    );
    assert_eq!(failure.cleanup.records.len(), 1);
    assert_eq!(failure.cleanup.records[0].outcome, CleanupOutcome::Failed);
    assert_eq!(
        failure.cleanup.records[0]
            .error
            .as_ref()
            .unwrap()
            .to_string(),
        "cleanup-credential-marker"
    );
    assert_exit(result, ExitCode::FAILURE);
}

#[tokio::test]
async fn task_failure_survives_successful_coordination_and_exits_failure() {
    let result = complete_startup(supervisor(ComponentResult::Failure), Ok(())).await;
    let report = result
        .as_ref()
        .unwrap_err()
        .downcast_ref::<ShutdownFailure>()
        .map(shutdown_report)
        .unwrap();
    assert!(!report.is_success());
    assert_eq!(report.tasks.len(), 1);
    let task = &report.tasks[0];
    assert_eq!(task.name, "component");
    assert_eq!(task.outcome, TaskOutcome::Failed);
    assert_eq!(
        task.error.as_ref().unwrap().to_string(),
        "task-credential-marker"
    );
    assert_exit(result, ExitCode::FAILURE);
}

const SIGNAL_DISPOSITION_CHILD: &str = "BATTER_SIGNAL_DISPOSITION_CHILD";
const SIGNAL_DISPOSITION_READY: &str = "signal-disposition-child-ready";

#[test]
fn unit_startup_does_not_capture_process_signals() {
    if std::env::var_os(SIGNAL_DISPOSITION_CHILD).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            complete_startup(supervisor(ComponentResult::Success), Ok(()))
                .await
                .unwrap();
        });
        println!("{SIGNAL_DISPOSITION_READY}");
        std::io::stdout().flush().unwrap();
        loop {
            thread::park();
        }
    }

    for (signal, number) in [
        (
            "TERM",
            tokio::signal::unix::SignalKind::terminate().as_raw_value(),
        ),
        (
            "INT",
            tokio::signal::unix::SignalKind::interrupt().as_raw_value(),
        ),
    ] {
        assert_default_signal_terminates_child(signal, number);
    }
}

fn assert_default_signal_terminates_child(signal: &str, number: i32) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::unit_startup_does_not_capture_process_signals",
            "--nocapture",
        ])
        .env(SIGNAL_DISPOSITION_CHILD, "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = child.stdout.take().unwrap();
    let (ready_sender, ready_receiver) = std::sync::mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut output = BufReader::new(output);
        let mut captured = String::new();
        loop {
            let mut line = String::new();
            match output.read_line(&mut line) {
                Ok(0) => return captured,
                Ok(_) => {
                    captured.push_str(&line);
                    if line.contains(SIGNAL_DISPOSITION_READY) {
                        let _ = ready_sender.try_send(());
                    }
                }
                Err(error) => panic!("signal child output failed: {error}"),
            }
        }
    });

    if ready_receiver.recv_timeout(Duration::from_secs(3)).is_err() {
        child.kill().unwrap();
        let status = child.wait().unwrap();
        let captured = reader.join().unwrap();
        panic!("signal child did not become ready: {status}; output={captured:?}");
    }
    let sent = Command::new("/bin/kill")
        .args([format!("-{signal}"), child.id().to_string()])
        .status()
        .unwrap();
    if !sent.success() {
        child.kill().unwrap();
        let _ = child.wait();
        let captured = reader.join().unwrap();
        panic!("failed to send SIG{signal}; output={captured:?}");
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let captured = reader.join().unwrap();
            assert_eq!(
                status.signal(),
                Some(number),
                "SIG{signal} was captured instead of terminating the child: {status}; output={captured:?}"
            );
            return;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            let captured = reader.join().unwrap();
            panic!("SIG{signal} did not terminate the child; output={captured:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn cleanup_failure_survives_successful_tasks_and_exits_failure() {
    let mut supervisor = supervisor(ComponentResult::Success);
    supervisor
        .on_cleanup("resource", || async {
            Err(std::io::Error::other("cleanup-credential-marker").into())
        })
        .unwrap();
    let result = complete_startup(supervisor, Ok(())).await;
    let report = result
        .as_ref()
        .unwrap_err()
        .downcast_ref::<ShutdownFailure>()
        .map(shutdown_report)
        .unwrap();
    assert!(!report.is_success());
    assert!(
        report
            .tasks
            .iter()
            .all(|task| task.outcome == TaskOutcome::Stopped)
    );
    assert_eq!(report.cleanup.records[0].outcome, CleanupOutcome::Failed);
    assert_eq!(
        report.cleanup.records[0]
            .error
            .as_ref()
            .unwrap()
            .to_string(),
        "cleanup-credential-marker"
    );
    assert_exit(result, ExitCode::FAILURE);
}

#[test]
fn unavailable_diagnostic_sink_does_not_change_failure_status() {
    let result = Err(std::io::Error::other("credential-marker").into());
    assert_eq!(report_exit(result, &mut &mut [][..]), ExitCode::FAILURE);
}

#[test]
fn exit_boundary_never_formats_or_traverses_an_unknown_error() {
    struct PrivateError;
    impl std::fmt::Debug for PrivateError {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            panic!("the CLI must not call Debug")
        }
    }
    impl std::fmt::Display for PrivateError {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            panic!("the CLI must not call Display")
        }
    }
    impl std::error::Error for PrivateError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            panic!("the CLI must not traverse unknown sources")
        }
    }
    assert_exit(Err(Box::new(PrivateError)), ExitCode::FAILURE);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ComponentResult {
    Failure,
    Success,
}

#[test]
fn compiled_migrator_contains_the_complete_catalog() {
    let catalog = batter_migrations::Catalog::load("migrations").expect("adopted migrations");
    let mut compiled = schema::MIGRATOR.iter();
    for file in catalog.files() {
        let migration = compiled.next().expect("compiled migration");
        assert_eq!(migration.version, file.version(), "{}", file.name());
        assert_eq!(
            migration.migration_type.is_down_migration(),
            file.direction() == batter_migrations::Direction::Down,
            "{}",
            file.name()
        );
        assert_eq!(migration.sql.as_str(), file.sql(), "{}", file.name());
    }
    assert!(compiled.next().is_none(), "no other compiled migrations");
}
