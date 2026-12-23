use crate::verification::{
    GrantRenderError, ManifestError, PlanError, PolicyError, VerificationError,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic};

impl RedactedDiagnostic for PolicyError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::AuthorityCapacity => DiagnosticCause::new(
                "sqlx.verification_policy_authority_capacity",
                "authority policy capacity exceeded",
            ),
            Self::AuthorityInputs { .. } => DiagnosticCause::new(
                "sqlx.verification_policy_authority_inputs",
                "authority policy input capacity exceeded",
            ),
            Self::DuplicateRequiredPrivilege => DiagnosticCause::new(
                "sqlx.verification_policy_duplicate_required_privilege",
                "duplicate required privilege",
            ),
            Self::ContradictoryRequiredPrivilege => DiagnosticCause::new(
                "sqlx.verification_policy_contradictory_required_privilege",
                "required privilege contradicts authority policy",
            ),
            Self::ParameterNameTooLarge => DiagnosticCause::new(
                "sqlx.verification_policy_parameter_name_too_large",
                "parameter name exceeds verification capacity",
            ),
            Self::InvalidIdentifier => DiagnosticCause::new(
                "sqlx.verification_policy_invalid_identifier",
                "invalid PostgreSQL verification identifier",
            ),
            Self::InvalidParameterName => DiagnosticCause::new(
                "sqlx.verification_policy_invalid_parameter_name",
                "invalid PostgreSQL configuration-parameter name",
            ),
            Self::InvalidRoutineType => DiagnosticCause::new(
                "sqlx.verification_policy_invalid_routine_type",
                "invalid canonical PostgreSQL routine type",
            ),
            Self::DuplicateMigrationVersion => DiagnosticCause::new(
                "sqlx.verification_policy_duplicate_migration_version",
                "duplicate migration version in verification policy",
            ),
            Self::MigrationChecksumTooLarge => DiagnosticCause::new(
                "sqlx.verification_policy_migration_checksum_too_large",
                "migration checksum exceeds the verification byte limit",
            ),
            Self::DuplicateAuthorityObject => DiagnosticCause::new(
                "sqlx.verification_policy_duplicate_authority_object",
                "duplicate authority object in verification policy",
            ),
            Self::ConflictingRelationKind => DiagnosticCause::new(
                "sqlx.verification_policy_conflicting_relation_kind",
                "PostgreSQL relation identity has conflicting object kinds",
            ),
            Self::InvalidObjectPrivilege => DiagnosticCause::new(
                "sqlx.verification_policy_invalid_object_privilege",
                "privilege is invalid for the PostgreSQL authority object",
            ),
            Self::ContradictoryAuthorityPrivilege => DiagnosticCause::new(
                "sqlx.verification_policy_contradictory_authority_privilege",
                "authority privilege declarations contradict one another",
            ),
            Self::InvalidSearchPathSetting => DiagnosticCause::new(
                "sqlx.verification_policy_invalid_search_path",
                "invalid exact SECURITY DEFINER search_path setting",
            ),
            Self::EmptySchemaInspection => DiagnosticCause::new(
                "sqlx.verification_policy_empty_schema_inspection",
                "schema verification scope is empty",
            ),
        }
    }
}

impl RedactedDiagnostic for PlanError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::AuthorityAlreadySelected => DiagnosticCause::new(
                "sqlx.verification_plan_authority_already_selected",
                "verification authority is already selected",
            ),
            Self::MigrationAlreadySelected => DiagnosticCause::new(
                "sqlx.verification_plan_migration_already_selected",
                "verification migration ledger is already selected",
            ),
            Self::SchemaInspectionAlreadySelected => DiagnosticCause::new(
                "sqlx.verification_plan_schema_inspection_already_selected",
                "verification schema inspection is already selected",
            ),
            Self::ConflictingRelationKind => DiagnosticCause::new(
                "sqlx.verification_plan_conflicting_relation_kind",
                "ledger identity conflicts with authority object kind",
            ),
            Self::ManagedObjectsAlreadySelected => DiagnosticCause::new(
                "sqlx.verification_plan_managed_objects_already_selected",
                "verification managed object manifest is already selected",
            ),
            Self::ConflictingLedger => DiagnosticCause::new(
                "sqlx.verification_plan_conflicting_ledger",
                "managed object ledger and migration ledger are the same relation",
            ),
        }
    }
}

impl RedactedDiagnostic for ManifestError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Policy(error) => error.diagnostic_cause(),
            Self::EmptyTarget => DiagnosticCause::new(
                "sqlx.verification_manifest_empty_target",
                "exact-role manifest group has no target",
            ),
            Self::InvalidObjectPrivilege => DiagnosticCause::new(
                "sqlx.verification_manifest_invalid_object_privilege",
                "privilege is invalid for the exact-role manifest object",
            ),
            Self::ContradictoryDeclaration => DiagnosticCause::new(
                "sqlx.verification_manifest_contradictory_declaration",
                "exact-role manifest declarations contradict one another",
            ),
            Self::MissingRelationDeclaration => DiagnosticCause::new(
                "sqlx.verification_manifest_missing_relation_declaration",
                "column group requires an explicit parent relation declaration",
            ),
        }
    }
}

impl RedactedDiagnostic for GrantRenderError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::InvalidRoleTarget => DiagnosticCause::new(
                "sqlx.grant_render_invalid_role_target",
                "invalid exact-role grant target",
            ),
            Self::MissingDatabaseContext => DiagnosticCause::new(
                "sqlx.grant_render_missing_database_context",
                "database grant requires explicit rendering context",
            ),
            Self::UnexpectedDatabaseContext => DiagnosticCause::new(
                "sqlx.grant_render_unexpected_database_context",
                "database rendering context supplied without a database grant",
            ),
        }
    }
}

const MAX_ROLLBACK_DEPTH: usize = 8;

fn verification_rollback_cause(source: &crate::SqlxFailure) -> DiagnosticCause {
    let inner = source.diagnostic_cause();
    DiagnosticCause::new(
        "sqlx.verification_rollback_failed",
        "PostgreSQL verification rollback failed",
    )
    .with_sqlstate(inner.sqlstate)
    .with_migration(inner.migration)
}

fn leaf_verification_cause(error: &VerificationError) -> DiagnosticCause {
    match error {
        VerificationError::Rollback { source, .. } => verification_rollback_cause(source),
        VerificationError::Native(error) => error.diagnostic_cause(),
        VerificationError::CatalogIdentity(error)
        | VerificationError::CatalogPolicyExpansion(error) => error.diagnostic_cause(),
        VerificationError::MissingSessionUser => DiagnosticCause::new(
            "sqlx.verification_missing_session_user",
            "PostgreSQL session user was absent from the role catalog",
        ),
        VerificationError::CatalogRows { .. } | VerificationError::CatalogCapacity => {
            DiagnosticCause::new(
                "sqlx.verification_catalog_capacity",
                "PostgreSQL verification catalog capacity exceeded",
            )
        }
        VerificationError::EvaluationCapacity => DiagnosticCause::new(
            "sqlx.verification_evaluation_capacity",
            "PostgreSQL verification evaluation capacity exceeded",
        ),
        VerificationError::ConnectionState => DiagnosticCause::new(
            "sqlx.verification_connection_state",
            "verification checkout retained managed transaction state",
        ),
    }
}

impl RedactedDiagnostic for VerificationError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let Self::Rollback {
            primary: Some(first_primary),
            source: outermost_source,
        } = self
        else {
            return leaf_verification_cause(self);
        };
        let mut fallback = verification_rollback_cause(outermost_source);
        let mut current = first_primary.as_ref();
        let mut remaining = MAX_ROLLBACK_DEPTH - 1;
        while let Self::Rollback { primary, source } = current {
            if remaining == 0 {
                return fallback;
            }
            if fallback.sqlstate.is_none() && fallback.migration.is_none() {
                let candidate = verification_rollback_cause(source);
                if candidate.sqlstate.is_some() || candidate.migration.is_some() {
                    fallback = candidate;
                }
            }
            let Some(next) = primary else {
                return fallback;
            };
            remaining -= 1;
            current = next;
        }
        let primary_cause = leaf_verification_cause(current);
        if primary_cause.sqlstate.is_some() || primary_cause.migration.is_some() {
            primary_cause
        } else {
            fallback
        }
    }
}
