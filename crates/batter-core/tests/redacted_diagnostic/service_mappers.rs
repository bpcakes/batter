use super::{SECRET, assert_redacted};
use batter_core::{
    DiagnosticCause, RedactedDiagnostic,
    cleanup::CleanupBudget,
    lifecycle::{ComponentExit, ProcessTaskError, ShutdownBudget, Supervisor},
    operation::OperationOwner,
    service::{self, NoDiagnostics, ServiceReadinessError},
    startup::Startup,
};
use std::{fmt, io, sync::Arc, time::Duration};
use tokio::sync::oneshot;

struct ForeignInitError(&'static str);

#[tokio::test(start_paused = true)]
async fn service_start_error_diagnostic_cause_with_projects_foreign_application_error() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let startup = Startup::protected(
        Supervisor::new(budget),
        OperationOwner::new(Duration::from_secs(20))
            .unwrap()
            .into_context(),
        cleanup,
        async move |_scope| Err::<(), ForeignInitError>(ForeignInitError(SECRET)),
    );
    let Err(start_err) = service::start_with_readiness(
        startup,
        NoDiagnostics,
        Some(tokio::time::Instant::now() + Duration::from_secs(10)),
    )
    .into_ready()
    .await
    else {
        panic!("expected startup failure");
    };
    let cause = start_err.diagnostic_cause_with(|err| {
        assert_eq!(err.0, SECRET);
        DiagnosticCause::new("foreign.startup", "foreign startup failed")
    });
    assert_eq!(cause.code, "foreign.startup");
    assert_redacted(cause);
}

#[tokio::test(start_paused = true)]
async fn service_start_error_diagnostic_cause_with_preserves_deadline_without_mapper() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let (entered, enter) = oneshot::channel();
    let startup = Startup::protected(
        Supervisor::new(budget),
        OperationOwner::new(Duration::from_secs(20))
            .unwrap()
            .into_context(),
        cleanup,
        async move |_scope| {
            entered.send(()).unwrap();
            std::future::pending::<()>().await;
            Ok::<(), ForeignInitError>(())
        },
    );
    let starting = service::start_with_readiness(
        startup,
        NoDiagnostics,
        Some(tokio::time::Instant::now() + second),
    );
    let observer = starting.observer();
    enter.await.unwrap();
    assert_eq!(
        observer.wait_ready().await,
        Err(ServiceReadinessError::DeadlineExceeded)
    );
    let Err(start_err) = starting.into_ready().await else {
        panic!("expected readiness deadline failure");
    };
    let cause =
        start_err.diagnostic_cause_with(|_| panic!("deadline must not invoke application mapper"));
    assert_eq!(cause.code, "service.readiness_deadline_exceeded");
    assert_redacted(cause);
}

#[tokio::test]
async fn service_outcome_supports_direct_wait_completion_and_diagnostic_cause_implements_trait() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();

    let clean_startup = Startup::protected(
        Supervisor::new(budget),
        OperationOwner::new(Duration::from_secs(5))
            .unwrap()
            .into_context(),
        cleanup,
        async move |scope| {
            scope
                .registration()
                .register("worker", |startup| async move {
                    let running = startup.acknowledge_started();
                    running.draining().await;
                    Ok(running.stopped())
                })
                .unwrap();
            Ok::<(), ForeignInitError>(())
        },
    );
    let owner = service::start(clean_startup, NoDiagnostics);
    let observer = owner.observer();
    assert_eq!(observer.wait_ready().await, Ok(()));
    owner.request_shutdown();
    let clean_completion = observer.wait().await;
    let clean_cause = clean_completion
        .service()
        .diagnostic_cause_with(|_| panic!("clean shutdown must not invoke init mapper"));
    assert_eq!(clean_cause.code, "shutdown.clean");

    let failing_startup = Startup::protected(
        Supervisor::new(budget),
        OperationOwner::new(Duration::from_secs(5))
            .unwrap()
            .into_context(),
        cleanup,
        async move |scope| {
            scope
                .registration()
                .register("worker", |startup| async move {
                    let _running = startup.acknowledge_started();
                    Err::<ComponentExit, _>(io::Error::other(format!("worker {SECRET}")).into())
                })
                .unwrap();
            Ok::<(), io::Error>(())
        },
    );
    let failing_owner = service::start(failing_startup, NoDiagnostics);
    let failing_completion = failing_owner.observer().wait().await;
    let failed_cause = failing_completion.service().diagnostic_cause();
    assert_eq!(failed_cause.code, "shutdown.task_failed");
    assert_redacted(failed_cause);

    fn accept_generic(value: &impl RedactedDiagnostic) -> DiagnosticCause {
        value.diagnostic_cause()
    }
    let dyn_ref: &dyn RedactedDiagnostic = &failed_cause;
    assert_eq!(accept_generic(&failed_cause), failed_cause);
    assert_eq!(dyn_ref.diagnostic_cause(), failed_cause);
}

#[derive(Debug)]
struct ForeignStdError(&'static str);

impl fmt::Display for ForeignStdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ForeignStdError {}

#[test]
fn process_task_error_diagnostic_cause_with_bridges_foreign_errors() {
    let failed = ProcessTaskError::Failed(Arc::new(ForeignStdError(SECRET)));
    let failed_cause = failed.diagnostic_cause_with(|err| {
        assert_eq!(err.0, SECRET);
        DiagnosticCause::new("foreign.process_task", "foreign process task failed")
    });
    assert_eq!(failed_cause.code, "foreign.process_task");
    assert_redacted(failed_cause);

    let terminated: ProcessTaskError<ForeignStdError> = ProcessTaskError::Terminated;
    let terminated_cause =
        terminated.diagnostic_cause_with(|_| panic!("terminated must not invoke error mapper"));
    assert_eq!(terminated_cause.code, "process.task_terminated");
}
