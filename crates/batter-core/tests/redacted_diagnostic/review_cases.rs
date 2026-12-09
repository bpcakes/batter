use super::{SECRET, assert_redacted};
use batter_core::{
    BoxError, DiagnosticCause, RedactedDiagnostic,
    admission::{AdmissionError, BlockingError, BulkheadError},
    cleanup::CleanupBudget,
    command::{Command, CommandCause, CommandFailure},
    lifecycle::{ShutdownBudget, Supervisor},
    operation::{Interruption, OperationError, OperationOwner, PhasedOperation},
    retry::{RetryError, RetryExecutionError, StopReason},
    service::{self, NoDiagnostics, ServiceOutcome, ServiceReadinessError},
    startup::{ApplicationError, Startup, StartupError},
};
use std::{io, sync::Arc, time::Duration};
use tokio::sync::oneshot;

struct ForeignError(&'static str);

#[tokio::test]
async fn erased_box_error_and_command_boundaries_emit_opaque_cause() {
    let erased: BoxError = io::Error::other(format!("erased {SECRET}")).into();
    let erased_cause = erased.diagnostic_cause();
    assert_eq!(erased_cause.code, "error.opaque");
    assert_eq!(erased_cause.sqlstate, None);
    assert_eq!(erased_cause.migration, None);
    assert_redacted(erased_cause);

    let shared: Arc<dyn std::error::Error + Send + Sync> =
        Arc::new(io::Error::other(format!("arc {SECRET}")));
    let shared_cause = shared.diagnostic_cause();
    assert_eq!(shared_cause.code, "error.opaque");
    assert_redacted(shared_cause);

    let op_failed: OperationError<BoxError> =
        OperationError::Failed(io::Error::other(format!("op {SECRET}")).into());
    assert_eq!(op_failed.diagnostic_cause().code, "error.opaque");
    assert_redacted(op_failed.diagnostic_cause());

    let op_deadline: OperationError<BoxError> =
        OperationError::Interrupted(Interruption::DeadlineExceeded);
    assert_eq!(
        op_deadline.diagnostic_cause().code,
        "operation.deadline_exceeded"
    );

    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let ctx = OperationOwner::new(Duration::from_secs(10))
        .unwrap()
        .into_context();
    let cmd_err: CommandFailure<(), BoxError> = Command::within(ctx, cleanup, move |_scope| {
        Box::pin(
            async move { Err::<(), BoxError>(io::Error::other(format!("cmd {SECRET}")).into()) },
        )
    })
    .unwrap()
    .start_without_signals()
    .finish()
    .await
    .unwrap_err();
    assert!(matches!(cmd_err, CommandFailure::Report(_)));
    assert_eq!(cmd_err.diagnostic_cause().code, "error.opaque");
    assert_redacted(cmd_err.diagnostic_cause());

    let owner = OperationOwner::new(Duration::from_secs(10)).unwrap();
    let cancelled_ctx = owner.context().clone();
    owner.cancel();
    let interrupted_cmd: CommandFailure<(), BoxError> =
        Command::within(cancelled_ctx, cleanup, move |_scope| {
            Box::pin(async move { Ok::<(), BoxError>(()) })
        })
        .unwrap()
        .start_without_signals()
        .finish()
        .await
        .unwrap_err();
    assert_eq!(
        interrupted_cmd.diagnostic_cause().code,
        "operation.cancelled"
    );
}

#[test]
fn diagnostic_cause_with_bridges_foreign_errors() {
    let failed = OperationError::Failed(ForeignError(SECRET));
    let cause = failed.diagnostic_cause_with(|err| {
        assert_eq!(err.0, SECRET);
        DiagnosticCause::new("foreign.failed", "foreign operation failed")
    });
    assert_eq!(cause.code, "foreign.failed");
    assert_redacted(cause);

    let interrupted: OperationError<ForeignError> =
        OperationError::Interrupted(Interruption::Cancelled);
    let interrupted_cause =
        interrupted.diagnostic_cause_with(|_| panic!("interruption must not invoke error mapper"));
    assert_eq!(interrupted_cause.code, "operation.cancelled");

    let cmd_cause = CommandCause::Failed(ForeignError(SECRET));
    let projected = cmd_cause.diagnostic_cause_with(|_| {
        DiagnosticCause::new("foreign.command", "foreign command failed")
    });
    assert_eq!(projected.code, "foreign.command");
    assert_redacted(projected);
}

#[tokio::test(start_paused = true)]
async fn service_start_error_preserves_readiness_deadline_exceeded() {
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
            Ok::<_, ApplicationError>(())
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
        panic!("expected readiness deadline startup failure");
    };
    assert_eq!(
        start_err.completion().readiness(),
        Err(ServiceReadinessError::DeadlineExceeded)
    );
    assert!(matches!(
        start_err.completion().service(),
        ServiceOutcome::StartupFailed(StartupError::Failed(_))
    ));
    let cause = start_err.diagnostic_cause();
    assert_eq!(cause.code, "service.readiness_deadline_exceeded");
    assert_redacted(cause);
}

#[tokio::test(start_paused = true)]
async fn service_start_error_keeps_application_cause_for_ordinary_failure() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let startup = Startup::protected(
        Supervisor::new(budget),
        OperationOwner::new(Duration::from_secs(20))
            .unwrap()
            .into_context(),
        cleanup,
        async move |_scope| {
            Err::<(), ApplicationError>(io::Error::other(format!("init {SECRET}")).into())
        },
    );
    let Err(start_err) = service::start_with_readiness(
        startup,
        NoDiagnostics,
        Some(tokio::time::Instant::now() + Duration::from_secs(10)),
    )
    .into_ready()
    .await
    else {
        panic!("expected startup application failure");
    };
    assert_eq!(
        start_err.completion().readiness(),
        Err(ServiceReadinessError::StoppedBeforeReady)
    );
    let cause = start_err.diagnostic_cause();
    assert_eq!(cause.code, "startup.application_failed");
    assert_redacted(cause);
}

#[tokio::test]
async fn phased_operation_panic_reports_operation_phase_panicked() {
    let ctx = OperationOwner::new(Duration::from_secs(5))
        .unwrap()
        .into_context();
    let phased_err = PhasedOperation::new(
        &ctx,
        Duration::from_millis(200),
        async |_| -> Result<(), io::Error> {
            panic!("phase boom {SECRET}");
        },
        async |_| Ok::<(), io::Error>(()),
    )
    .unwrap()
    .start()
    .wait()
    .await
    .unwrap_err();
    let cause = phased_err.diagnostic_cause();
    assert_eq!(cause.code, "operation.phase_panicked");
    assert_eq!(cause.summary, "operation phase panicked");
    assert_redacted(cause);
}

#[tokio::test]
async fn command_failure_and_report_diagnostic_cause_with_bridges_foreign_errors() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let ctx = OperationOwner::new(Duration::from_secs(10))
        .unwrap()
        .into_context();

    let work_failure: CommandFailure<(), ForeignError> =
        Command::within(ctx.clone(), cleanup, move |_scope| {
            Box::pin(async move { Err::<(), ForeignError>(ForeignError(SECRET)) })
        })
        .unwrap()
        .start_without_signals()
        .finish()
        .await
        .unwrap_err();
    let projected = work_failure.diagnostic_cause_with(|err| {
        assert_eq!(err.0, SECRET);
        DiagnosticCause::new("foreign.command_work", "foreign command work failed")
    });
    assert_eq!(projected.code, "foreign.command_work");
    assert_redacted(projected);

    let CommandFailure::Report(report) = &work_failure else {
        panic!("expected command report");
    };
    let report_projected = report.diagnostic_cause_with(|_| {
        DiagnosticCause::new("foreign.command_report", "foreign command report failed")
    });
    assert_eq!(report_projected.code, "foreign.command_report");
    assert_redacted(report_projected);

    let cleanup_failure: CommandFailure<(), ForeignError> =
        Command::within(ctx, cleanup, move |scope| {
            Box::pin(async move {
                scope
                    .reserve_cleanup("resource")
                    .unwrap()
                    .register(|| async {
                        Err(io::Error::other(format!("cleanup {SECRET}")).into())
                    });
                Ok::<(), ForeignError>(())
            })
        })
        .unwrap()
        .start_without_signals()
        .finish()
        .await
        .unwrap_err();
    let cleanup_cause = cleanup_failure
        .diagnostic_cause_with(|_| panic!("work succeeded so error mapper must not run"));
    assert_eq!(cleanup_cause.code, "cleanup.failed");
    assert_redacted(cleanup_cause);
}

#[test]
fn admission_interruption_is_distinct_from_in_flight_interruption() {
    let adm_cancelled = AdmissionError::Interrupted(Interruption::Cancelled).diagnostic_cause();
    let op_cancelled = Interruption::Cancelled.diagnostic_cause();
    assert_eq!(adm_cancelled.code, "admission.cancelled");
    assert_ne!(adm_cancelled.code, op_cancelled.code);
    assert_ne!(adm_cancelled.summary, op_cancelled.summary);

    let adm_deadline =
        AdmissionError::Interrupted(Interruption::DeadlineExceeded).diagnostic_cause();
    let op_deadline = Interruption::DeadlineExceeded.diagnostic_cause();
    assert_eq!(adm_deadline.code, "admission.deadline_exceeded");
    assert_ne!(adm_deadline.code, op_deadline.code);

    let bulkhead_not_admitted: BulkheadError<io::Error> =
        BulkheadError::NotAdmitted(AdmissionError::Interrupted(Interruption::Cancelled));
    let bulkhead_in_flight: BulkheadError<io::Error> =
        BulkheadError::Operation(OperationError::Interrupted(Interruption::Cancelled));
    assert_eq!(
        bulkhead_not_admitted.diagnostic_cause().code,
        "admission.cancelled"
    );
    assert_eq!(
        bulkhead_in_flight.diagnostic_cause().code,
        "operation.cancelled"
    );

    let blocking_not_admitted =
        BlockingError::NotAdmitted(AdmissionError::Interrupted(Interruption::DeadlineExceeded));
    let blocking_abandoned = BlockingError::Abandoned(Interruption::DeadlineExceeded);
    assert_eq!(
        blocking_not_admitted.diagnostic_cause().code,
        "admission.deadline_exceeded"
    );
    assert_eq!(
        blocking_abandoned.diagnostic_cause().code,
        "blocking.abandoned_deadline_exceeded"
    );
}

#[test]
fn retry_and_bulkhead_diagnostic_cause_with_bridge_foreign_errors() {
    let retry_stopped = RetryError::Stopped {
        attempts: 2,
        reason: StopReason::NotRetryable,
        error: ForeignError(SECRET),
    };
    let stopped_cause = retry_stopped.diagnostic_cause_with(|err| {
        assert_eq!(err.0, SECRET);
        DiagnosticCause::new("foreign.retry", "foreign retry failure")
    });
    assert_eq!(stopped_cause.code, "foreign.retry");
    assert_redacted(stopped_cause);

    let retry_interrupted: RetryError<ForeignError> = RetryError::Interrupted {
        attempts: 1,
        reason: Interruption::Cancelled,
        last_error: None,
    };
    let interrupted_cause = retry_interrupted
        .diagnostic_cause_with(|_| panic!("interruption must not invoke error mapper"));
    assert_eq!(interrupted_cause.code, "operation.cancelled");

    let attempt_deadline: RetryExecutionError<&'static str> =
        RetryExecutionError::AttemptDeadlineExceeded {
            attempts: 3,
            last_error: Some(SECRET),
        };
    let deadline_cause = attempt_deadline
        .diagnostic_cause_with(|_| panic!("attempt deadline must not invoke error mapper"));
    assert_eq!(deadline_cause.code, "retry.attempt_deadline_exceeded");
    assert_redacted(deadline_cause);

    let str_stopped: RetryExecutionError<&'static str> = RetryExecutionError::Stopped {
        attempts: 2,
        reason: StopReason::AttemptsExhausted,
        error: SECRET,
    };
    let str_cause =
        str_stopped.diagnostic_cause_with(|_| DiagnosticCause::new("foreign.str", "str error"));
    assert_eq!(str_cause.code, "foreign.str");
    assert_redacted(str_cause);

    let bulkhead_rejected: BulkheadError<ForeignError> =
        BulkheadError::NotAdmitted(AdmissionError::Overloaded);
    assert_eq!(
        bulkhead_rejected
            .diagnostic_cause_with(|_| panic!("not admitted must not invoke error mapper"))
            .code,
        "admission.overloaded"
    );
    let bulkhead_failed = BulkheadError::Operation(OperationError::Failed(ForeignError(SECRET)));
    let bh_cause = bulkhead_failed
        .diagnostic_cause_with(|_| DiagnosticCause::new("foreign.bulkhead", "bulkhead failure"));
    assert_eq!(bh_cause.code, "foreign.bulkhead");
    assert_redacted(bh_cause);
}
