mod catalog_impls;
#[cfg(test)]
mod tests;

use crate::{
    Error, ReaperError, RuntimeError, RuntimeSettlement, RuntimeShutdownFailure,
    RuntimeShutdownReport, RuntimeShutdownSignalError, RuntimeStartupStopped, SchedulerError,
    WorkerError,
    config::{JobsConfigValidationError, JobsEnvironmentError},
    registry::JobRegistryError,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic};

impl RedactedDiagnostic for Error {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Scheduler(error) => error.diagnostic_cause(),
            Self::Worker(error) => error.diagnostic_cause(),
            Self::Reaper(error) => error.diagnostic_cause(),
            Self::Runtime(error) => error.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for SchedulerError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::BeginTransaction { source }
            | Self::CommitTransaction { source }
            | Self::ClaimDueSchedules { source }
            | Self::SavepointCreate { source, .. }
            | Self::SavepointRollback { source, .. }
            | Self::SavepointRelease { source, .. }
            | Self::DeferFailedSchedule { source, .. }
            | Self::EnqueueScheduledJob { source, .. }
            | Self::MarkScheduleFired { source, .. } => source.diagnostic_cause(),
            Self::InvalidCronExpression { .. } => DiagnosticCause::new(
                "runledger.scheduler_invalid_cron",
                "schedule cron expression is invalid",
            ),
            Self::ClaimedScheduleMissing { .. } => DiagnosticCause::new(
                "runledger.scheduler_claimed_missing",
                "claimed schedule was missing before update",
            ),
        }
    }
}

impl RedactedDiagnostic for WorkerError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::ClaimJobs { source, .. }
            | Self::SetRunningProgress { source, .. }
            | Self::ReleaseUnstartedClaim { source, .. }
            | Self::CompleteSuccess { source, .. }
            | Self::CompleteContinuation { source, .. }
            | Self::CompleteFailure { source, .. }
            | Self::Heartbeat { source, .. } => source.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for ReaperError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::ReapExpiredLeases { source, .. } => source.diagnostic_cause(),
        }
    }
}

impl RedactedDiagnostic for JobsConfigValidationError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::EmptyWorkerId => DiagnosticCause::new(
                "runledger.config_empty_worker_id",
                "jobs config worker_id must not be empty",
            ),
            Self::ZeroPollInterval => DiagnosticCause::new(
                "runledger.config_zero_poll_interval",
                "jobs config poll_interval must be greater than zero",
            ),
            Self::InvalidClaimBatchSize { .. } => DiagnosticCause::new(
                "runledger.config_invalid_claim_batch_size",
                "jobs config claim_batch_size is out of range",
            ),
            Self::InvalidLeaseTtlSeconds { .. } => DiagnosticCause::new(
                "runledger.config_invalid_lease_ttl",
                "jobs config lease_ttl_seconds must be positive",
            ),
            Self::InvalidMaxGlobalConcurrency => DiagnosticCause::new(
                "runledger.config_invalid_max_concurrency",
                "jobs config max_global_concurrency must be positive",
            ),
            Self::ZeroReaperInterval => DiagnosticCause::new(
                "runledger.config_zero_reaper_interval",
                "jobs config reaper_interval must be greater than zero",
            ),
            Self::ZeroSchedulePollInterval => DiagnosticCause::new(
                "runledger.config_zero_schedule_poll_interval",
                "jobs config schedule_poll_interval must be greater than zero",
            ),
            Self::InvalidReaperRetryDelayMs { .. } => DiagnosticCause::new(
                "runledger.config_invalid_reaper_retry_delay",
                "jobs config reaper_retry_delay_ms must be positive",
            ),
        }
    }
}

impl RedactedDiagnostic for JobsEnvironmentError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.runtime_invalid_environment",
            "jobs runtime environment setting is invalid",
        )
    }
}

impl RedactedDiagnostic for RuntimeError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::InvalidEnvironment(error) => error.diagnostic_cause(),
            Self::InvalidJobsConfig { source } => source.diagnostic_cause(),
            Self::MixedRegistrySources => DiagnosticCause::new(
                "runledger.runtime_mixed_registry_sources",
                "supervisor builder received both a job registry and a job catalog",
            ),
            Self::MissingRegistry { .. } => DiagnosticCause::new(
                "runledger.runtime_missing_registry",
                "supervisor builder requires a job registry when worker or reaper loops are enabled",
            ),
            Self::MissingTokioRuntime { .. } => DiagnosticCause::new(
                "runledger.runtime_missing_tokio_runtime",
                "supervisor builder requires an active Tokio runtime",
            ),
            Self::IncompatibleShutdownClocks => DiagnosticCause::new(
                "runledger.runtime_incompatible_shutdown_clocks",
                "enclosing and native supervisors require comparable shutdown clocks",
            ),
            Self::ShutdownTimeoutTooLarge { .. } => DiagnosticCause::new(
                "runledger.runtime_shutdown_timeout_too_large",
                "jobs runtime shutdown timeout is too large to represent",
            ),
            Self::ShutdownBudgetOverflow { .. } => DiagnosticCause::new(
                "runledger.runtime_shutdown_budget_overflow",
                "jobs runtime shutdown budget overflows",
            ),
        }
    }
}

impl RedactedDiagnostic for JobRegistryError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::DuplicateJobType { .. } => DiagnosticCause::new(
                "runledger.registry_duplicate_job_type",
                "job type is already registered",
            ),
        }
    }
}

impl RedactedDiagnostic for RuntimeStartupStopped {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.runtime_startup_stopped",
            "runtime startup stopped",
        )
    }
}

impl RedactedDiagnostic for RuntimeShutdownSignalError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new(
            "runledger.shutdown_signal_failed",
            "jobs runtime shutdown signal failed",
        )
    }
}

impl RedactedDiagnostic for RuntimeShutdownFailure {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Signal { source } => source.diagnostic_cause(),
            Self::SignalPanicked => DiagnosticCause::new(
                "runledger.shutdown_signal_panicked",
                "jobs runtime shutdown signal panicked",
            ),
            Self::LoopExitedUnexpectedly { .. } => DiagnosticCause::new(
                "runledger.shutdown_loop_exited",
                "jobs runtime loop completed unexpectedly",
            ),
            Self::LoopInvalidConfig { source, .. } => source.diagnostic_cause(),
            Self::LoopJoin { source, .. } => {
                if source.is_panic() {
                    DiagnosticCause::new(
                        "runledger.shutdown_loop_panicked",
                        "jobs runtime loop panicked",
                    )
                } else {
                    DiagnosticCause::new(
                        "runledger.shutdown_loop_join_failed",
                        "failed joining jobs runtime loop",
                    )
                }
            }
            Self::DescendantJoin { source, .. } => {
                if source.is_panic() {
                    DiagnosticCause::new(
                        "runledger.shutdown_descendant_panicked",
                        "jobs runtime descendant panicked",
                    )
                } else {
                    DiagnosticCause::new(
                        "runledger.shutdown_descendant_join_failed",
                        "failed joining jobs runtime descendant",
                    )
                }
            }
            Self::CallbackInterrupted { .. } => DiagnosticCause::new(
                "runledger.shutdown_callback_interrupted",
                "jobs runtime callback was interrupted while stopping",
            ),
            Self::EvictedStopInterruptions { .. } => DiagnosticCause::new(
                "runledger.shutdown_evicted_stop_interruptions",
                "jobs runtime history evicted stop-time callback interruptions",
            ),
            Self::EarlierCallbackInterruptions { .. } => DiagnosticCause::new(
                "runledger.shutdown_earlier_callback_interruptions",
                "jobs runtime observed callback interruptions before stopping began",
            ),
            Self::UnsampledInterruptions { .. } => DiagnosticCause::new(
                "runledger.shutdown_unsampled_interruptions",
                "jobs runtime could not timestamp interruptions before the native stop request",
            ),
            Self::GracefulTimeout => DiagnosticCause::new(
                "runledger.shutdown_graceful_timeout",
                "jobs runtime work did not settle within the graceful allowance",
            ),
            Self::AbortTimeout { .. } => DiagnosticCause::new(
                "runledger.shutdown_abort_timeout",
                "jobs runtime tasks did not settle within the abort allowance",
            ),
            Self::UnrepresentableDeadline => DiagnosticCause::new(
                "runledger.shutdown_unrepresentable_deadline",
                "jobs runtime shutdown budget could not be represented as a deadline",
            ),
            Self::SettlementInterrupted => DiagnosticCause::new(
                "runledger.shutdown_settlement_interrupted",
                "jobs runtime settlement owner ended before completing observation",
            ),
        }
    }
}

impl RedactedDiagnostic for RuntimeShutdownReport {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self.failure() {
            Some(failure) => failure.diagnostic_cause(),
            None => DiagnosticCause::new(
                "runledger.shutdown_clean",
                "jobs runtime shutdown completed cleanly",
            ),
        }
    }
}

impl RedactedDiagnostic for RuntimeSettlement {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Clean(_) => DiagnosticCause::new(
                "runledger.shutdown_clean",
                "jobs runtime shutdown completed cleanly",
            ),
            Self::StoppedWithFailures(outcome) => outcome.failure().diagnostic_cause(),
            Self::Unsettled(outcome) => outcome.failure().diagnostic_cause(),
        }
    }
}
