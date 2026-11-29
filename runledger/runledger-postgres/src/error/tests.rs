use super::*;

#[test]
fn classifies_job_idempotency_constraint() {
    let spec = classify_database_error(
        &ErrorKind::UniqueViolation,
        Some("23505"),
        Some("uq_job_queue_type_idempotency_org"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Conflict);
    assert_eq!(spec.code, "job.already_enqueued");
}

#[test]
fn classifies_global_job_idempotency_constraint() {
    let spec = classify_database_error(
        &ErrorKind::UniqueViolation,
        Some("23505"),
        Some("uq_job_queue_type_idempotency_global"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Conflict);
    assert_eq!(spec.code, "job.already_enqueued");
}

#[test]
fn classifies_workflow_idempotency_constraint() {
    let spec = classify_database_error(
        &ErrorKind::UniqueViolation,
        Some("23505"),
        Some("uq_workflow_runs_type_idempotency_org"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Conflict);
    assert_eq!(spec.code, "workflow.already_enqueued");
}

#[test]
fn classifies_global_workflow_idempotency_constraint() {
    let spec = classify_database_error(
        &ErrorKind::UniqueViolation,
        Some("23505"),
        Some("uq_workflow_runs_type_idempotency_global"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Conflict);
    assert_eq!(spec.code, "workflow.already_enqueued");
}

#[test]
fn classifies_job_definition_fk_constraint() {
    let spec = classify_database_error(
        &ErrorKind::ForeignKeyViolation,
        Some("23503"),
        Some("fk_job_queue_job_type"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Validation);
    assert_eq!(spec.code, "job.definition_not_found");
}

#[test]
fn classifies_job_runtime_config_definition_fk_constraint() {
    let spec = classify_database_error(
        &ErrorKind::ForeignKeyViolation,
        Some("23503"),
        Some("fk_job_runtime_configs_job_type"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Validation);
    assert_eq!(spec.code, "job.definition_not_found");
}

#[test]
fn classifies_job_organization_fk_constraint() {
    let spec = classify_database_error(
        &ErrorKind::ForeignKeyViolation,
        Some("23503"),
        Some("fk_job_queue_organization"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Validation);
    assert_eq!(spec.code, "job.organization_not_found");
}

#[test]
fn classifies_workflow_linkage_symmetry_constraint() {
    let spec = classify_database_error(
        &ErrorKind::CheckViolation,
        Some("23514"),
        Some("os_workflow_job_linkage_symmetry"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Validation);
    assert_eq!(spec.code, "workflow.linkage_symmetry_violation");
}

#[test]
fn classifies_workflow_linkage_symmetry_trigger_table_constraint() {
    let spec = classify_database_error(
        &ErrorKind::CheckViolation,
        Some("23514"),
        Some("os_workflow_job_linkage_symmetry_trigger_table"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Validation);
    assert_eq!(spec.code, "workflow.linkage_symmetry_trigger_table_invalid");
}

#[test]
fn classifies_workflow_linkage_cutover_audit_constraints() {
    for constraint in [
        "os_workflow_job_linkage_expand_audit",
        "os_workflow_job_linkage_expand_rollback_audit",
        "os_workflow_job_linkage_contract_audit",
    ] {
        let spec =
            classify_database_error(&ErrorKind::CheckViolation, Some("23514"), Some(constraint));
        assert_eq!(spec.code, "workflow.linkage_cutover_audit_failed");
    }
}

#[test]
fn classifies_workflow_linkage_compatibility_trigger_table_constraint() {
    let spec = classify_database_error(
        &ErrorKind::CheckViolation,
        Some("23514"),
        Some("os_workflow_job_linkage_compatibility_trigger_table"),
    );
    assert_eq!(
        spec.code,
        "workflow.linkage_compatibility_trigger_table_invalid"
    );
}

#[test]
fn classifies_external_gate_downgrade_blocked_constraint() {
    let spec = classify_database_error(
        &ErrorKind::CheckViolation,
        Some("23514"),
        Some("os_workflow_external_gate_downgrade_waiting_runs_exist"),
    );
    assert_eq!(spec.category, QueryErrorCategory::Validation);
    assert_eq!(spec.code, "workflow.external_gate_downgrade_blocked");
}

#[test]
fn custom_constraint_classifier_takes_precedence() {
    let spec = classify_query_error_with_constraint_classifier(
        &ErrorKind::UniqueViolation,
        Some("23505"),
        Some("os_custom_override"),
        |constraint| {
            (constraint == "os_custom_override").then_some(FrameworkConstraintSpec::new(
                QueryErrorCategory::Forbidden,
                "custom.override",
                "Custom override wins.",
            ))
        },
    );
    assert_eq!(spec.category(), QueryErrorCategory::Forbidden);
    assert_eq!(spec.code(), "custom.override");
    assert_eq!(spec.client_message(), "Custom override wins.");
}

#[test]
fn query_error_debug_omits_internal_message() {
    let error = QueryError::from_classified(
        QueryErrorCategory::Conflict,
        "job.idempotency_conflict",
        "Job enqueue retry conflicts with the existing idempotency key.",
        "internal context includes secret-idempotency-key",
    );

    let debug = format!("{error:?}");
    assert_eq!(
        debug,
        "QueryError { category: Conflict, kind: None, code: \"job.idempotency_conflict\", client_message: \"Job enqueue retry conflicts with the existing idempotency key.\", sqlstate: None, constraint: None, has_source: false }"
    );
    assert!(!debug.contains("secret-idempotency-key"));

    let display = error.to_string();
    assert_eq!(
        display,
        "Job enqueue retry conflicts with the existing idempotency key."
    );
    assert!(!display.contains("secret-idempotency-key"));
}

#[test]
fn query_error_from_sqlx_uses_sanitized_display_and_debug() {
    let error = QueryError::from_sqlx(
        sqlx::Error::Protocol("internal secret-idempotency-key detail".into()),
        Some("sensitive context"),
    );

    let display = error.to_string();
    assert_eq!(display, "Database operation failed.");
    assert!(!display.contains("secret-idempotency-key"));

    let debug = format!("{error:?}");
    assert!(debug.contains("db.query_failed"));
    assert!(!debug.contains("secret-idempotency-key"));
    assert!(error.internal_message().contains("secret-idempotency-key"));
    assert!(std::error::Error::source(&error).is_some());
    assert!(error.source_arc().is_some());
}

#[test]
fn sanitized_diagnostics_omit_internal_message_and_source() {
    let error = QueryError::from_sqlx(
        sqlx::Error::Protocol("database detail includes secret-idempotency-key".into()),
        Some("sensitive context includes secret-idempotency-key"),
    );

    let diagnostics = error.sanitized_diagnostics();

    assert_eq!(diagnostics.code(), "db.query_failed");
    assert_eq!(diagnostics.sqlstate(), None);
    assert_eq!(diagnostics.constraint(), None);
    let debug = format!("{diagnostics:?}");
    assert!(debug.contains("db.query_failed"));
    assert!(!debug.contains("secret-idempotency-key"));
}

#[test]
fn typed_query_error_from_classified_sqlx_preserves_source_without_leaking_display() {
    let error = QueryError::from_sqlx_with_kind(
        QueryErrorKind::WorkflowReleaseConflict,
        "internal context includes secret-lock-key",
        sqlx::Error::Protocol("database detail includes secret-lock-key".into()),
    );

    assert_eq!(error.category(), QueryErrorCategory::Conflict);
    assert_eq!(error.kind(), Some(QueryErrorKind::WorkflowReleaseConflict));
    assert_eq!(error.code(), "workflow.release_conflict");
    assert_eq!(
        error.client_message(),
        "Workflow step release conflicted with another workflow mutation."
    );
    assert!(error.internal_message().contains("secret-lock-key"));
    assert!(error.source_arc().is_some());
    assert!(std::error::Error::source(&error).is_some());

    let display = error.to_string();
    assert_eq!(
        display,
        "Workflow step release conflicted with another workflow mutation."
    );
    assert!(!display.contains("secret-lock-key"));

    let debug = format!("{error:?}");
    assert_eq!(
        debug,
        "QueryError { category: Conflict, kind: Some(WorkflowReleaseConflict), code: \"workflow.release_conflict\", client_message: \"Workflow step release conflicted with another workflow mutation.\", sqlstate: None, constraint: None, has_source: true }"
    );
    assert!(!debug.contains("secret-lock-key"));
}

#[test]
fn lease_decode_query_error_preserves_typed_error_with_sanitized_display() {
    let error = QueryError::from_lease_decode_error(JobLeaseDecodeError::LeasedMissingOwner);
    assert_eq!(error.category(), QueryErrorCategory::Internal);
    assert_eq!(error.kind(), None);
    assert_eq!(error.code(), "job.invalid_persisted_lease_state");
    assert_eq!(
        error.client_message(),
        "Job queue row contains invalid persisted lease state."
    );
    assert_eq!(
        error.lease_decode_error(),
        Some(JobLeaseDecodeError::LeasedMissingOwner)
    );
    assert_eq!(
        error.internal_message(),
        "LEASED job_queue row requires worker_id"
    );
    assert_eq!(
        error.to_string(),
        "Job queue row contains invalid persisted lease state."
    );
}

#[test]
fn fixed_query_error_kind_metadata_is_exhaustive_and_stable() {
    let cases = [
        (
            QueryErrorKind::JobLeaseOwnerMismatch,
            QueryErrorCategory::Forbidden,
            "job.lease_owner_mismatch",
            "Job lease is not currently held by this worker.",
        ),
        (
            QueryErrorKind::JobInvalidCompletionProgress,
            QueryErrorCategory::Validation,
            "job.invalid_completion_progress",
            "Job completion progress is invalid.",
        ),
        (
            QueryErrorKind::JobInvalidContinuationDelay,
            QueryErrorCategory::Validation,
            "job.invalid_continuation_delay",
            "Job continuation delay is too large.",
        ),
        (
            QueryErrorKind::JobInvalidRetryTiming,
            QueryErrorCategory::Validation,
            "job.invalid_retry_timing",
            "Job retry timing is invalid.",
        ),
        (
            QueryErrorKind::JobUnstartedClaimReleaseNotApplicable,
            QueryErrorCategory::Validation,
            "job.unstarted_claim_release_not_applicable",
            "Job claim cannot be released as unstarted.",
        ),
        (
            QueryErrorKind::JobWorkflowHandlerContinuationNotEnabled,
            QueryErrorCategory::Validation,
            "job.workflow_handler_continuation_not_enabled",
            "Workflow step handler continuation is not enabled.",
        ),
        (
            QueryErrorKind::JobWorkflowRequeueNotSupported,
            QueryErrorCategory::Validation,
            "job.workflow_requeue_not_supported",
            "Workflow-managed jobs cannot be requeued directly.",
        ),
        (
            QueryErrorKind::PostgresLockNotAvailable,
            QueryErrorCategory::Internal,
            "db.query_failed",
            "Database operation failed.",
        ),
        (
            QueryErrorKind::WorkflowReleaseConflict,
            QueryErrorCategory::Conflict,
            "workflow.release_conflict",
            "Workflow step release conflicted with another workflow mutation.",
        ),
    ];

    for (kind, expected_category, expected_code, expected_client_message) in cases {
        let error = QueryError::from_kind(kind, "internal detail");

        assert_eq!(error.kind(), Some(kind));
        assert_eq!(error.category(), expected_category);
        assert_eq!(error.code(), expected_code);
        assert_eq!(error.client_message(), expected_client_message);
    }
}

#[test]
fn maps_only_postgres_lock_not_available_to_a_runtime_policy_kind() {
    assert_eq!(
        QueryErrorKind::from_sqlstate(Some("55P03")),
        Some(QueryErrorKind::PostgresLockNotAvailable)
    );
    assert_eq!(QueryErrorKind::from_sqlstate(Some("57014")), None);
    assert_eq!(QueryErrorKind::from_sqlstate(None), None);
}

#[test]
fn classifies_permission_denied() {
    let spec = classify_database_error(&ErrorKind::Other, Some("42501"), None);
    assert_eq!(spec.category, QueryErrorCategory::Forbidden);
    assert_eq!(spec.code, "db.permission_denied");
}

#[test]
fn falls_back_to_internal_for_unmapped_errors() {
    let spec = classify_database_error(&ErrorKind::Other, Some("99999"), Some("not_mapped"));
    assert_eq!(spec.category, QueryErrorCategory::Internal);
    assert_eq!(spec.code, "db.query_failed");
}
