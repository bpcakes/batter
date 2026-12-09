use crate::{
    Error, ReaperError, RuntimeError, RuntimeShutdownFailure, RuntimeShutdownSignalError,
    RuntimeStartupStopped, SchedulerError, WorkerError,
    catalog::{CatalogError, JobBindingError},
    config::JobsConfigValidationError,
    registry::JobRegistryError,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic};
use runledger_core::jobs::JobType;
use std::{io, sync::Arc};
use uuid::Uuid;

const SECRET: &str = "runtime-secret-4b2e";

fn assert_redacted(cause: DiagnosticCause) {
    let rendered = format!("{cause} {cause:?}");
    assert!(
        !rendered.contains(SECRET),
        "secret leaked into diagnostic cause: {rendered}"
    );
}

#[test]
fn runtime_scheduler_worker_reaper_and_catalog_errors_redact_secrets() {
    let sched = Error::Scheduler(SchedulerError::InvalidCronExpression {
        schedule_id: Uuid::nil(),
        schedule_name: format!("sched_{SECRET}"),
        cron_expr: format!("* * {SECRET}"),
    });
    let sched_cause = sched.diagnostic_cause();
    assert_eq!(sched_cause.code, "runledger.scheduler_invalid_cron");
    assert_redacted(sched_cause);

    let worker = Error::Worker(WorkerError::ClaimJobs {
        worker_id: format!("worker_{SECRET}"),
        source: runledger_postgres::Error::ConnectionError(format!("postgres://u:{SECRET}@h")),
    });
    let worker_cause = worker.diagnostic_cause();
    assert_eq!(worker_cause.code, "runledger.connection_error");
    assert_redacted(worker_cause);

    let reaper = Error::Reaper(ReaperError::ReapExpiredLeases {
        batch_size: 10,
        retry_delay_ms: 1000,
        source: runledger_postgres::Error::ConfigError(format!("cfg {SECRET}")),
    });
    let reaper_cause = reaper.diagnostic_cause();
    assert_eq!(reaper_cause.code, "runledger.config_error");
    assert_redacted(reaper_cause);

    let rt = Error::Runtime(RuntimeError::InvalidJobsConfig {
        source: JobsConfigValidationError::EmptyWorkerId,
    });
    assert_eq!(
        rt.diagnostic_cause().code,
        "runledger.config_empty_worker_id"
    );

    let catalog = CatalogError::DuplicateJobType {
        job_type: format!("jobs.{SECRET}"),
    };
    let catalog_cause = catalog.diagnostic_cause();
    assert_eq!(catalog_cause.code, "runledger.catalog_duplicate_job_type");
    assert_redacted(catalog_cause);

    let binding = JobBindingError::MissingHandler(format!("handler_{SECRET}"));
    let binding_cause = binding.diagnostic_cause();
    assert_eq!(binding_cause.code, "runledger.binding_missing_handler");
    assert_redacted(binding_cause);

    let registry = JobRegistryError::DuplicateJobType {
        job_type: JobType::new("jobs.example"),
    };
    assert_eq!(
        registry.diagnostic_cause().code,
        "runledger.registry_duplicate_job_type"
    );

    assert_eq!(
        RuntimeStartupStopped.diagnostic_cause().code,
        "runledger.runtime_startup_stopped"
    );

    let signal = RuntimeShutdownSignalError::new(io::Error::other(format!("sig {SECRET}")));
    let signal_cause = signal.diagnostic_cause();
    assert_eq!(signal_cause.code, "runledger.shutdown_signal_failed");
    assert_redacted(signal_cause);
}

#[tokio::test]
async fn runtime_shutdown_failure_redacts_panicked_join_payload() {
    let join_err = tokio::spawn(async {
        panic!("panic payload {SECRET}");
    })
    .await
    .expect_err("task should panic");
    let failure = RuntimeShutdownFailure::LoopJoin {
        task: "worker",
        source: Arc::new(join_err),
    };
    let cause = failure.diagnostic_cause();
    assert_eq!(cause.code, "runledger.shutdown_loop_panicked");
    assert_redacted(cause);
}

#[test]
fn runtime_shutdown_report_implements_redacted_diagnostic() {
    use crate::{
        RuntimeShutdownCause, RuntimeShutdownReport, RuntimeShutdownSettlement,
        settlement::RuntimeShutdownObservations,
    };

    let clean = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        Vec::new(),
        RuntimeShutdownSettlement::Settled,
        RuntimeShutdownObservations {
            deadline_error: None,
            signal_error: None,
            signal_panic: None,
        },
        Vec::new(),
        0,
    );
    let clean_cause = clean.diagnostic_cause();
    assert_eq!(clean_cause.code, "runledger.shutdown_clean");
    assert_eq!(clean_cause, clean.classify().diagnostic_cause());

    let timed_out = RuntimeShutdownReport::new(
        RuntimeShutdownCause::Requested,
        Vec::new(),
        Vec::new(),
        RuntimeShutdownSettlement::GracefulTimeout,
        RuntimeShutdownObservations {
            deadline_error: None,
            signal_error: None,
            signal_panic: None,
        },
        Vec::new(),
        0,
    );
    let timeout_cause = timed_out.diagnostic_cause();
    assert_eq!(timeout_cause.code, "runledger.shutdown_graceful_timeout");
    assert_eq!(timeout_cause, timed_out.classify().diagnostic_cause());
}
