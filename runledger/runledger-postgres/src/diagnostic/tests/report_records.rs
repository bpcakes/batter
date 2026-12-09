use super::{SECRET, assert_redacted};
use crate::jobs::{
    JobEnqueueIntentPromotionError, ReapExpiredLeaseCleanupError, ReapExpiredLeaseCleanupOperation,
    ReapExpiredLeaseDeferredError,
};
use batter_core::{RedactedDiagnostic, SqlState};
use sqlx::types::Uuid;

#[test]
fn job_report_failure_records_redact_db_strings_and_validate_sqlstate() {
    let deferred = ReapExpiredLeaseDeferredError {
        job_id: Uuid::nil(),
        run_number: 1,
        attempt: 2,
        error_code: format!("code_{SECRET}"),
        error_message: format!("detail {SECRET}"),
        sqlstate: Some("40P01".to_owned()),
    };
    let deferred_cause = deferred.diagnostic_cause();
    assert_eq!(deferred_cause.code, "runledger.reap_expired_lease_deferred");
    assert_eq!(deferred_cause.sqlstate, SqlState::parse("40P01"));
    assert_redacted(deferred_cause);

    let invalid_deferred = ReapExpiredLeaseDeferredError {
        job_id: Uuid::nil(),
        run_number: 1,
        attempt: 2,
        error_code: format!("code_{SECRET}"),
        error_message: format!("detail {SECRET}"),
        sqlstate: Some(format!("bad-{SECRET}")),
    };
    let invalid_cause = invalid_deferred.diagnostic_cause();
    assert_eq!(invalid_cause.code, "runledger.reap_expired_lease_deferred");
    assert_eq!(invalid_cause.sqlstate, None);
    assert_redacted(invalid_cause);

    let workflow_cleanup = ReapExpiredLeaseCleanupError {
        operation: ReapExpiredLeaseCleanupOperation::WorkflowActiveClaims,
        error: format!("cleanup {SECRET}"),
    };
    let wf_cause = workflow_cleanup.diagnostic_cause();
    assert_eq!(
        wf_cause.code,
        "runledger.reap_cleanup_workflow_active_claims_failed"
    );
    assert_redacted(wf_cause);

    let resource_cleanup = ReapExpiredLeaseCleanupError {
        operation: ReapExpiredLeaseCleanupOperation::ExecutionResourceClaims,
        error: format!("cleanup {SECRET}"),
    };
    let res_cause = resource_cleanup.diagnostic_cause();
    assert_eq!(
        res_cause.code,
        "runledger.reap_cleanup_execution_resource_claims_failed"
    );
    assert_redacted(res_cause);

    let promotion =
        JobEnqueueIntentPromotionError::new(format!("promo_{SECRET}"), format!("detail {SECRET}"));
    let promo_cause = promotion.diagnostic_cause();
    assert_eq!(promo_cause.code, "runledger.intent_promotion_failed");
    assert_redacted(promo_cause);
}
