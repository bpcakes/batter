use crate::catalog::{CatalogError, JobBindingError};
use batter_core::{DiagnosticCause, RedactedDiagnostic};

impl RedactedDiagnostic for CatalogError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::SyncFailure(source)
            | Self::DefinitionSyncFailure { source, .. }
            | Self::CommitFailure(source)
            | Self::CriticalSectionTimeoutFailure(source)
            | Self::DefinitionSyncValidationFailure(source)
            | Self::ScheduleLockFailure(source)
            | Self::DefinitionLockFailure(source)
            | Self::ScheduleCheckFailure(source)
            | Self::DefinitionInspectFailure(source)
            | Self::DisableAbsentFailure(source)
            | Self::ScheduleSyncFailure(source)
            | Self::ScheduleSyncCriticalSectionFailure(source)
            | Self::ScheduleSyncEntryFailure { source, .. }
            | Self::DeactivateAbsentSchedulesFailure(source)
            | Self::ScheduleSyncCommitFailure(source) => source.diagnostic_cause(),
            Self::DefinitionCatalogSyncFailure(_) => DiagnosticCause::new(
                "runledger.catalog_sync_failed",
                "failed to sync job definitions with persistence error",
            ),
            Self::WorkflowBuild(_) => DiagnosticCause::new(
                "runledger.catalog_workflow_build_failed",
                "workflow enqueue definition is invalid",
            ),
            Self::ActiveScheduleForAbsentJobType { .. } => DiagnosticCause::new(
                "runledger.catalog_sync_active_schedule_absent_job_type",
                "active schedule references an absent catalog job type",
            ),
            Self::ActiveScheduleForDisabledJobType { .. } => DiagnosticCause::new(
                "runledger.catalog_sync_active_schedule_disabled_job_type",
                "active schedule references a disabled catalog job type",
            ),
            other => catalog_validation_cause(other),
        }
    }
}

fn catalog_validation_cause(error: &CatalogError) -> DiagnosticCause {
    match error {
        CatalogError::InvalidJobType { .. } | CatalogError::InvalidHandlerJobType { .. } => {
            DiagnosticCause::new(
                "runledger.catalog_invalid_job_type",
                "catalog job type identifier is invalid",
            )
        }
        CatalogError::HandlerJobTypeMismatch { .. } => DiagnosticCause::new(
            "runledger.catalog_handler_job_type_mismatch",
            "declared job type does not match handler job type",
        ),
        CatalogError::DuplicateJobType { .. } => DiagnosticCause::new(
            "runledger.catalog_duplicate_job_type",
            "job type is already registered in the catalog",
        ),
        CatalogError::InvalidDefinitionValue { .. }
        | CatalogError::InvalidJobDefinitionValue { .. } => DiagnosticCause::new(
            "runledger.catalog_invalid_definition",
            "catalog job definition value is invalid",
        ),
        CatalogError::InvalidFailureCode => DiagnosticCause::new(
            "runledger.catalog_invalid_failure_code",
            "catalog failure code must not be empty",
        ),
        CatalogError::InvalidRetryDelay => DiagnosticCause::new(
            "runledger.catalog_invalid_retry_delay",
            "catalog retry delay override must be positive",
        ),
        CatalogError::InvalidExactSyncScope
        | CatalogError::InvalidExactSyncScopeJobType { .. }
        | CatalogError::EmptyExactSyncCatalog
        | CatalogError::JobTypeOutsideExactSyncScope { .. } => DiagnosticCause::new(
            "runledger.catalog_invalid_sync_scope",
            "catalog exact sync scope is invalid",
        ),
        CatalogError::UnknownJobType { .. } => DiagnosticCause::new(
            "runledger.catalog_unknown_job_type",
            "job type is not registered in the catalog",
        ),
        CatalogError::DisabledJobType { .. } => DiagnosticCause::new(
            "runledger.catalog_disabled_job_type",
            "job type is disabled in the catalog",
        ),
        CatalogError::InvalidExactScheduleSyncScope
        | CatalogError::InvalidExactScheduleSyncScopeName { .. }
        | CatalogError::DuplicateExactScheduleSyncScopeName { .. }
        | CatalogError::ScheduleNameOutsideExactSyncScope { .. }
        | CatalogError::DuplicateScheduleName { .. }
        | CatalogError::InvalidScheduleSpec { .. }
        | CatalogError::DuplicateScheduleNameInSyncBatch { .. } => DiagnosticCause::new(
            "runledger.catalog_invalid_schedule",
            "catalog schedule specification or sync scope is invalid",
        ),
        _ => DiagnosticCause::new(
            "runledger.catalog_error",
            "Runledger catalog operation failed",
        ),
    }
}

impl RedactedDiagnostic for JobBindingError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Catalog(error) => error.diagnostic_cause(),
            Self::MissingHandler(_) => DiagnosticCause::new(
                "runledger.binding_missing_handler",
                "catalog job type is missing a registered handler",
            ),
            Self::UnknownHandler(_) => DiagnosticCause::new(
                "runledger.binding_unknown_handler",
                "handler references a job type absent from the catalog",
            ),
        }
    }
}
