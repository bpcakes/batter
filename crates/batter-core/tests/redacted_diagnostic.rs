//! Redacted diagnostic contract tests.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "redacted_diagnostic/review_cases.rs"]
mod review_cases;
#[path = "redacted_diagnostic/service_mappers.rs"]
mod service_mappers;

use batter_core::{
    ConfigurationError, DiagnosticCause, PanicPayloadBusy, RedactedDiagnostic, RegistrationError,
    SqlState,
    admission::{
        Admission, AdmissionError, BlockingError, Bulkhead, BulkheadCapacity, BulkheadError,
    },
    cleanup::{CleanupBudget, CleanupStack},
    command::{Command, CommandCause, CommandFailure},
    lifecycle::{
        ComponentExit, Fatal, ProcessAdmissionError, ProcessTaskError, ShutdownBudget,
        ShutdownFailure, ShutdownOutcome, SignalRegistrationError, Supervisor,
    },
    operation::{Interruption, OperationError, OperationOwner, PhasedOperation, RootDeadline},
    periodic::{PeriodicFailure, PeriodicInitializationExpired},
    readiness::ReadinessConditionError,
    retry::{RetryError, RetryExecutionError, StopReason},
    service::{self, NoDiagnostics, ServiceReadinessError},
    settings::{RedactedError, SettingsError, SettingsSource},
    startup::{ApplicationError, InitializationError, Startup, StartupCause, StartupFailure},
};
use std::{io, sync::Arc, time::Duration};

const SECRET: &str = "super-secret-token-9f4e";

fn assert_redacted(cause: DiagnosticCause) {
    let rendered = format!("{cause} {cause:?}");
    assert!(!rendered.contains(SECRET), "secret leaked into: {rendered}");
}

#[test]
fn sqlstate_accepts_only_five_ascii_digits_or_uppercase_letters() {
    for valid in [
        "00000", "23505", "42P01", "55P03", "0A000", "XX000", "P0001",
    ] {
        let state = SqlState::parse(valid).unwrap();
        assert_eq!(state.as_str(), valid);
        assert_eq!(state.as_bytes(), valid.as_bytes());
        assert_eq!(state.class(), &valid[..2]);
        assert_eq!(state.as_ref(), valid);
        assert_eq!(state, valid);
        assert_eq!(valid, state);
        assert_eq!(state.to_string(), valid);
        assert_eq!(format!("{state:?}"), format!("SqlState(\"{valid}\")"));
    }

    for invalid in [
        "",
        "2350",
        "235055",
        "42p01",
        "abcde",
        "2350 ",
        " 2350",
        "2350;",
        "235\n5",
        "235\x005",
        "235\"5",
        "2350-",
        "2350_",
        "2350é",
        "éé1",
        "2350\u{00C9}",
    ] {
        assert_eq!(SqlState::parse(invalid), None);
    }
}

#[test]
fn diagnostic_cause_formatting_and_dyn_dispatch_work() {
    let plain = DiagnosticCause::new("operation.cancelled", "cancelled");
    assert_eq!(plain.to_string(), "operation.cancelled: cancelled");

    let with_state = plain.with_sqlstate(SqlState::parse("23505"));
    assert_eq!(
        with_state.to_string(),
        "operation.cancelled: cancelled (sqlstate=23505)"
    );

    let with_migration = plain.with_migration(Some(202609090001));
    assert_eq!(
        with_migration.to_string(),
        "operation.cancelled: cancelled (migration=202609090001)"
    );

    let with_both = with_state.with_migration(Some(42));
    assert_eq!(
        with_both.to_string(),
        "operation.cancelled: cancelled (sqlstate=23505, migration=42)"
    );

    let err = ConfigurationError::InvalidReserve;
    let dyn_ref: &dyn RedactedDiagnostic = &err;
    let boxed: Box<dyn RedactedDiagnostic> = Box::new(ConfigurationError::InvalidReserve);
    let shared: Arc<dyn RedactedDiagnostic> = Arc::new(ConfigurationError::InvalidReserve);
    assert_eq!(dyn_ref.diagnostic_cause(), boxed.diagnostic_cause());
    assert_eq!(dyn_ref.diagnostic_cause(), shared.diagnostic_cause());
    assert_eq!(
        dyn_ref.diagnostic_cause().code,
        "configuration.invalid_reserve"
    );
}

#[test]
fn core_static_and_io_errors_classify_without_leaking_values() {
    assert_eq!(
        ConfigurationError::Zero("budget").diagnostic_cause().code,
        "configuration.zero"
    );
    assert_eq!(
        ConfigurationError::TooLarge("budget")
            .diagnostic_cause()
            .code,
        "configuration.too_large"
    );
    assert_eq!(
        ConfigurationError::InvalidBackoff.diagnostic_cause().code,
        "configuration.invalid_backoff"
    );
    assert_eq!(
        ConfigurationError::InvalidHealthTiming
            .diagnostic_cause()
            .code,
        "configuration.invalid_health_timing"
    );
    assert_eq!(
        RegistrationError::InvalidName.diagnostic_cause().code,
        "registration.invalid_name"
    );
    assert_eq!(
        RegistrationError::Duplicate("worker")
            .diagnostic_cause()
            .code,
        "registration.duplicate_name"
    );
    assert_eq!(
        PanicPayloadBusy.diagnostic_cause().code,
        "panic.payload_busy"
    );
    assert_eq!(
        ReadinessConditionError::InvalidName.diagnostic_cause().code,
        "readiness.invalid_name"
    );
    assert_eq!(
        PeriodicInitializationExpired { name: "sync" }
            .diagnostic_cause()
            .code,
        "periodic.initialization_expired"
    );
    assert_eq!(
        ServiceReadinessError::DeadlineExceeded
            .diagnostic_cause()
            .code,
        "service.readiness_deadline_exceeded"
    );
    assert_eq!(
        ServiceReadinessError::StoppedBeforeReady
            .diagnostic_cause()
            .code,
        "service.stopped_before_ready"
    );

    let io_err = io::Error::new(io::ErrorKind::PermissionDenied, format!("open {SECRET}"));
    let io_cause = io_err.diagnostic_cause();
    assert_eq!(io_cause.code, "io.permission_denied");
    assert_redacted(io_cause);

    let signal_err = SignalRegistrationError::Install(io_err);
    let signal_cause = signal_err.diagnostic_cause();
    assert_eq!(signal_cause.code, "signal.install_failed");
    assert_redacted(signal_cause);
}

#[test]
fn operation_retry_settings_and_admission_errors_delegate_and_redact() {
    let secret_io = || io::Error::new(io::ErrorKind::TimedOut, format!("dial {SECRET}"));
    let op_failed: OperationError<io::Error> = OperationError::Failed(secret_io());
    assert_eq!(op_failed.diagnostic_cause().code, "io.timed_out");
    assert_redacted(op_failed.diagnostic_cause());

    let op_deadline: OperationError<io::Error> =
        OperationError::Interrupted(Interruption::DeadlineExceeded);
    assert_eq!(
        op_deadline.diagnostic_cause().code,
        "operation.deadline_exceeded"
    );

    let retry_stopped = RetryError::Stopped {
        attempts: 3,
        reason: StopReason::AttemptsExhausted,
        error: secret_io(),
    };
    assert_eq!(retry_stopped.diagnostic_cause().code, "io.timed_out");
    assert_redacted(retry_stopped.diagnostic_cause());

    let retry_exec = RetryExecutionError::<io::Error>::AttemptDeadlineExceeded {
        attempts: 2,
        last_error: Some(secret_io()),
    };
    assert_eq!(
        retry_exec.diagnostic_cause().code,
        "retry.attempt_deadline_exceeded"
    );
    assert_redacted(retry_exec.diagnostic_cause());

    let redacted = RedactedError::new("database_url", "invalid URL", format!("url={SECRET}"));
    let redacted_cause = redacted.diagnostic_cause();
    assert_eq!(redacted_cause.code, "settings.invalid");
    assert_eq!(redacted_cause.summary, "invalid URL");
    assert_redacted(redacted_cause);

    let source_err = SettingsSource::from_pairs([
        ("SECRET_KEY".into(), SECRET.into()),
        ("SECRET_KEY".into(), SECRET.into()),
    ])
    .unwrap_err();
    let settings_cause = source_err.diagnostic_cause();
    assert_eq!(settings_cause.code, "settings.duplicate_key");
    assert_redacted(settings_cause);

    let missing = SettingsError::new("api_key", "missing value").with_cause(secret_io());
    assert_eq!(missing.diagnostic_cause().code, "settings.missing_value");
    assert_redacted(missing.diagnostic_cause());

    assert_eq!(
        AdmissionError::Overloaded.diagnostic_cause().code,
        "admission.overloaded"
    );
    assert_eq!(
        BulkheadError::<io::Error>::NotAdmitted(AdmissionError::Closed)
            .diagnostic_cause()
            .code,
        "admission.closed"
    );
    assert_eq!(
        ProcessAdmissionError::Full.diagnostic_cause().code,
        "process.full"
    );
    assert_eq!(Fatal(secret_io()).diagnostic_cause().code, "io.timed_out");
    assert_eq!(
        ProcessTaskError::<io::Error>::Terminated
            .diagnostic_cause()
            .code,
        "process.task_terminated"
    );
    assert_eq!(
        PeriodicFailure::Fatal(secret_io()).diagnostic_cause().code,
        "io.timed_out"
    );
}

#[tokio::test]
async fn join_blocking_phased_and_command_redact_secrets() {
    let panic_join = tokio::spawn(async {
        panic!("panic payload {SECRET}");
    })
    .await
    .unwrap_err();
    let join_cause = panic_join.diagnostic_cause();
    assert_eq!(join_cause.code, "task.panicked");
    assert_redacted(join_cause);

    let bulkhead = Bulkhead::new(BulkheadCapacity::new(1).unwrap());
    let ctx = OperationOwner::new(Duration::from_secs(10))
        .unwrap()
        .into_context();
    let blocking_err = bulkhead
        .run_blocking(&ctx, Admission::Reject, move || {
            panic!("blocking {SECRET}");
        })
        .await
        .unwrap_err();
    assert!(matches!(blocking_err, BlockingError::Panicked(_)));
    assert_eq!(blocking_err.diagnostic_cause().code, "blocking.panicked");
    assert_redacted(blocking_err.diagnostic_cause());

    let expired = OperationOwner::at(RootDeadline::at(tokio::time::Instant::now())).into_context();
    let tracked = expired
        .run_tracked("tracked.secret", |_| async { Ok::<(), io::Error>(()) })
        .await
        .unwrap_err();
    assert_eq!(
        tracked.diagnostic_cause().code,
        "operation.not_started_deadline_exceeded"
    );

    let phased_err = PhasedOperation::new(
        &ctx,
        Duration::from_millis(200),
        async |_| Err::<(), io::Error>(io::Error::other(format!("work {SECRET}"))),
        async |_| Ok::<(), io::Error>(()),
    )
    .unwrap()
    .start()
    .wait()
    .await
    .unwrap_err();
    assert_eq!(phased_err.diagnostic_cause().code, "io.error");
    assert_redacted(phased_err.diagnostic_cause());

    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let cmd_err = Command::within(ctx.clone(), cleanup, move |_scope| {
        Box::pin(async move {
            Err::<(), io::Error>(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("cmd {SECRET}"),
            ))
        })
    })
    .unwrap()
    .start_without_signals()
    .finish()
    .await
    .unwrap_err();
    assert!(matches!(cmd_err, CommandFailure::Report(_)));
    assert_eq!(cmd_err.diagnostic_cause().code, "io.connection_refused");
    assert_redacted(cmd_err.diagnostic_cause());

    let cmd_cause: CommandCause<io::Error> = CommandCause::Interrupted(Interruption::Cancelled);
    assert_eq!(cmd_cause.diagnostic_cause().code, "operation.cancelled");
}

#[tokio::test]
async fn startup_shutdown_and_service_redact_secrets() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();

    let app_err = ApplicationError::from(io::Error::other(format!("app {SECRET}")));
    let init_err: InitializationError<ApplicationError> = InitializationError::Application(app_err);
    assert_eq!(
        init_err.diagnostic_cause().code,
        "startup.application_failed"
    );
    assert_redacted(init_err.diagnostic_cause());

    let startup_failure = StartupFailure {
        stage: "init",
        cause: StartupCause::Failed(InitializationError::Application(io::Error::new(
            io::ErrorKind::NotFound,
            format!("startup {SECRET}"),
        ))),
        destruction_panic: None,
        cleanup: CleanupStack::new().close(cleanup).await,
    };
    assert_eq!(startup_failure.diagnostic_cause().code, "io.not_found");
    assert_redacted(startup_failure.diagnostic_cause());

    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let mut supervisor = Supervisor::new(budget);
    supervisor
        .register("worker", |startup| async move {
            let _running = startup.acknowledge_started();
            Err::<ComponentExit, _>(io::Error::other(format!("task {SECRET}")).into())
        })
        .unwrap();
    let shutdown_err = supervisor.start().wait_checked().await.unwrap_err();
    assert!(matches!(shutdown_err, ShutdownFailure::Report(_)));
    assert_eq!(shutdown_err.diagnostic_cause().code, "shutdown.task_failed");
    assert_redacted(shutdown_err.diagnostic_cause());

    let startup = Startup::protected(
        Supervisor::new(budget),
        OperationOwner::new(second).unwrap().into_context(),
        cleanup,
        async move |_scope| {
            Err::<(), ApplicationError>(io::Error::other(format!("service init {SECRET}")).into())
        },
    );
    let Err(start_err) = service::start_with_readiness(startup, NoDiagnostics, None)
        .into_ready()
        .await
    else {
        panic!("expected startup failure");
    };
    assert_eq!(
        start_err.diagnostic_cause().code,
        "startup.application_failed"
    );
    assert_redacted(start_err.diagnostic_cause());
}

#[tokio::test(start_paused = true)]
async fn forced_cancellation_with_failed_cleanup_reports_cleanup_diagnostic() {
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let mut supervisor = Supervisor::new(budget);
    supervisor
        .register("slow.cooperative", |startup| async move {
            let running = startup.acknowledge_started();
            running.cancelled().await;
            Ok(running.stopped())
        })
        .unwrap();
    supervisor
        .on_cleanup("postgres.pool", || async {
            Err(io::Error::other(format!("pool close {SECRET}")).into())
        })
        .unwrap();

    let running = supervisor.start();
    running.status().wait_ready().await.unwrap();
    let ShutdownOutcome::Failed(failed) = running.shutdown_outcome().await else {
        panic!("expected Failed");
    };
    assert!(failed.report().unwrap().forced_cancellation);
    assert_eq!(failed.diagnostic_cause().code, "cleanup.failed");
    assert_eq!(
        failed.report().unwrap().diagnostic_cause().code,
        "cleanup.failed"
    );
    assert_redacted(failed.diagnostic_cause());
}
