use batter_core::RedactedDiagnostic;
use runledger_core::jobs::{JobExecutionError, JobFailure, JobProgressValidationError};

#[test]
fn job_execution_error_classifies_all_variants_and_redacts_json_errors() {
    let progress = || JobProgressValidationError::NegativeDone { actual: -1 };
    for (error, code) in [
        (JobExecutionError::LeaseLost, "job.lease_owner_mismatch"),
        (JobExecutionError::DeadlineElapsed, "job.timeout_exceeded"),
        (
            JobExecutionError::PersistenceFailed,
            "job.progress_persist_failed",
        ),
        (
            JobExecutionError::InvalidProgress(progress()),
            "job.invalid_progress",
        ),
    ] {
        assert_eq!(
            error.diagnostic_cause().code,
            code,
            "{error:?} diagnostic code"
        );
        assert_eq!(
            JobFailure::from(error).code,
            code,
            "JobFailure shares the {code} code"
        );
    }

    let secret = "secret-checkpoint-marker-4b9a";
    let json_err = serde_json::from_str::<u64>(&format!("\"{secret}\""))
        .expect_err("type mismatch embeds offending JSON string in serde_json::Error");
    assert!(
        json_err.to_string().contains(secret),
        "source serde_json::Error must carry the secret marker to prove redaction"
    );
    let checkpoint_cause = JobExecutionError::InvalidCheckpoint(json_err).diagnostic_cause();
    assert_eq!(
        checkpoint_cause.code, "job.invalid_checkpoint",
        "invalid checkpoint code"
    );
    let rendered = format!("{checkpoint_cause} {checkpoint_cause:?}");
    assert!(
        !rendered.contains(secret),
        "checkpoint diagnostic must not leak JSON error input: {rendered}"
    );
}
