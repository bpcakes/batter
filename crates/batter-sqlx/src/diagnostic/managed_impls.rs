use crate::managed::{
    ManagedApplyError, ManagedApplyWithError, ManagedObjectError, ManagedReleaseError,
};
use batter_core::{DiagnosticCause, RedactedDiagnostic};

impl RedactedDiagnostic for ManagedObjectError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::SourceHeader => DiagnosticCause::new(
                "sqlx.managed_object_source_header",
                "managed object source header is invalid",
            ),
            Self::SourceIdentity => DiagnosticCause::new(
                "sqlx.managed_object_source_identity",
                "managed object source identity does not match declaration",
            ),
            Self::SourceStatement => DiagnosticCause::new(
                "sqlx.managed_object_source_statement",
                "managed object source must contain one valid statement",
            ),
            Self::SourceTooLarge => DiagnosticCause::new(
                "sqlx.managed_object_source_too_large",
                "managed object source exceeds the size limit",
            ),
            Self::TemporaryNamespace => DiagnosticCause::new(
                "sqlx.managed_object_temporary_namespace",
                "managed object cannot target a temporary namespace",
            ),
            Self::ReservedLedger => DiagnosticCause::new(
                "sqlx.managed_object_reserved_ledger",
                "managed object conflicts with the reserved ledger relation",
            ),
            Self::DuplicateObject { .. } => DiagnosticCause::new(
                "sqlx.managed_object_duplicate",
                "managed object manifest contains a duplicate object",
            ),
            Self::DuplicateRetirement { .. } => DiagnosticCause::new(
                "sqlx.managed_object_duplicate_retirement",
                "managed object manifest contains a duplicate retirement",
            ),
            Self::RetiredObjectDeclared { .. } => DiagnosticCause::new(
                "sqlx.managed_object_retired_declared",
                "managed object is both declared and retired",
            ),
            Self::Capacity => DiagnosticCause::new(
                "sqlx.managed_object_capacity",
                "managed object manifest exceeds capacity",
            ),
            Self::EmptyManifest => DiagnosticCause::new(
                "sqlx.managed_object_empty_manifest",
                "managed object manifest is empty",
            ),
        }
    }
}

impl RedactedDiagnostic for ManagedReleaseError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Downgrade { .. } => DiagnosticCause::new(
                "sqlx.managed_release_downgrade",
                "managed object release revision cannot downgrade installed revision",
            ),
            Self::RevisionConflict { .. } => DiagnosticCause::new(
                "sqlx.managed_release_revision_conflict",
                "managed object release revision conflicts with installed digest",
            ),
            Self::LegacyBaselineRequired => DiagnosticCause::new(
                "sqlx.managed_release_legacy_baseline_required",
                "managed object release requires a legacy baseline",
            ),
            Self::InvalidLedger => DiagnosticCause::new(
                "sqlx.managed_release_invalid_ledger",
                "managed object ledger state is invalid",
            ),
        }
    }
}

impl RedactedDiagnostic for ManagedApplyError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match self {
            Self::Release(error) => error.diagnostic_cause(),
            Self::Migration(error) | Self::Statement(error) => error.diagnostic_cause(),
            Self::LedgerShape => DiagnosticCause::new(
                "sqlx.managed_apply_ledger_shape",
                "managed object ledger relation has an unexpected shape",
            ),
            Self::Capacity => DiagnosticCause::new(
                "sqlx.managed_apply_capacity",
                "managed object apply exceeded capacity limit",
            ),
            Self::IdentityMismatch { .. } => DiagnosticCause::new(
                "sqlx.managed_apply_identity_mismatch",
                "managed object statement did not affect its declared identity",
            ),
            Self::PublicExecuteRetained { .. } => DiagnosticCause::new(
                "sqlx.managed_apply_public_execute_retained",
                "PUBLIC execute privilege remained on a managed routine",
            ),
            Self::AbandonedObjects { .. } => DiagnosticCause::new(
                "sqlx.managed_apply_abandoned_objects",
                "managed objects still exist but are neither declared nor retired",
            ),
            Self::CommitUnconfirmed(error) => {
                let inner = error.diagnostic_cause();
                DiagnosticCause::new(
                    "sqlx.managed_apply_commit_unconfirmed",
                    "managed object apply commit was not confirmed",
                )
                .with_sqlstate(inner.sqlstate)
                .with_migration(inner.migration)
            }
        }
    }
}

impl<E> ManagedApplyWithError<E> {
    /// Extract a redacted diagnostic cause by projecting an application error
    /// with `map`.
    #[must_use]
    pub fn diagnostic_cause_with(
        &self,
        map: impl FnOnce(&E) -> DiagnosticCause,
    ) -> DiagnosticCause {
        match self {
            Self::Apply(error) => error.diagnostic_cause(),
            Self::Application(error) => map(error),
            Self::Unconfirmed { error, application } => {
                let recovery = error.diagnostic_cause();
                let (sqlstate, migration) =
                    if recovery.sqlstate.is_some() || recovery.migration.is_some() {
                        (recovery.sqlstate, recovery.migration)
                    } else if let Some(app_error) = application {
                        let app = map(app_error);
                        (app.sqlstate, app.migration)
                    } else {
                        (None, None)
                    };
                DiagnosticCause::new(
                    "sqlx.managed_apply_unconfirmed",
                    "managed application transaction is unconfirmed",
                )
                .with_sqlstate(sqlstate)
                .with_migration(migration)
            }
            Self::ManagedStateChanged => DiagnosticCause::new(
                "sqlx.managed_apply_state_changed",
                "application SQL changed managed object state",
            ),
        }
    }
}

impl ManagedApplyWithError<sqlx::Error> {
    /// Extract value-free, secret-safe diagnostic metadata when the application
    /// SQL error is a native [`sqlx::Error`].
    #[must_use]
    pub fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(super::sqlx_diagnostic_cause)
    }
}

impl<E: RedactedDiagnostic> RedactedDiagnostic for ManagedApplyWithError<E> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        self.diagnostic_cause_with(RedactedDiagnostic::diagnostic_cause)
    }
}
