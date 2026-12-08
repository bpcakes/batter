use crate::{NonTransactionalMigration, PgProfileError, SqlxFailure};
use batter_core::{DiagnosticCause, RedactedDiagnostic, SqlState};

const MAX_DIAGNOSTIC_DEPTH: usize = 8;

/// Extract value-free diagnostic metadata from a native [`sqlx::Error`].
/// Preserves validated [`SqlState`] and migration versions without copying server, SQL, or I/O text.
#[must_use]
pub fn sqlx_diagnostic_cause(error: &sqlx::Error) -> DiagnosticCause {
    sqlx_diagnostic_cause_bounded(error, MAX_DIAGNOSTIC_DEPTH)
}

/// Extract value-free diagnostic metadata from a native [`sqlx::migrate::MigrateError`].
/// Preserves migration versions and validated [`SqlState`] without copying SQL or server text.
#[must_use]
pub fn migrate_diagnostic_cause(error: &sqlx::migrate::MigrateError) -> DiagnosticCause {
    migrate_diagnostic_cause_bounded(error, MAX_DIAGNOSTIC_DEPTH)
}

fn sqlx_diagnostic_cause_bounded(error: &sqlx::Error, remaining: usize) -> DiagnosticCause {
    if remaining == 0 {
        return DiagnosticCause::new("sqlx.other", "database operation failed");
    }
    match error {
        sqlx::Error::Configuration(source) => {
            configuration_diagnostic_cause(source.as_ref(), remaining)
        }
        sqlx::Error::InvalidArgument(_) => {
            DiagnosticCause::new("sqlx.invalid_argument", "invalid database argument")
        }
        sqlx::Error::Database(database_error) => {
            let sqlstate = database_error.code().as_deref().and_then(SqlState::parse);
            DiagnosticCause::new("sqlx.database_error", "database returned an error")
                .with_sqlstate(sqlstate)
        }
        sqlx::Error::Io(_) => DiagnosticCause::new("sqlx.io", "database I/O communication failed"),
        sqlx::Error::Tls(_) => {
            DiagnosticCause::new("sqlx.tls", "database TLS handshake or transport failed")
        }
        sqlx::Error::Protocol(_) => {
            DiagnosticCause::new("sqlx.protocol", "database wire protocol error")
        }
        sqlx::Error::RowNotFound => {
            DiagnosticCause::new("sqlx.row_not_found", "database query returned no rows")
        }
        sqlx::Error::TypeNotFound { .. } => {
            DiagnosticCause::new("sqlx.type_not_found", "database type was not found")
        }
        sqlx::Error::ColumnIndexOutOfBounds { .. } => DiagnosticCause::new(
            "sqlx.column_index_out_of_bounds",
            "database column index was out of bounds",
        ),
        sqlx::Error::ColumnNotFound(_) => {
            DiagnosticCause::new("sqlx.column_not_found", "database column was not found")
        }
        sqlx::Error::ColumnDecode { .. } => DiagnosticCause::new(
            "sqlx.column_decode",
            "database column value could not be decoded",
        ),
        sqlx::Error::Encode(_) => DiagnosticCause::new(
            "sqlx.encode",
            "database query parameter could not be encoded",
        ),
        sqlx::Error::Decode(_) => {
            DiagnosticCause::new("sqlx.decode", "database value could not be decoded")
        }
        sqlx::Error::AnyDriverError(_) => {
            DiagnosticCause::new("sqlx.any_driver", "database driver mapping failed")
        }
        sqlx::Error::PoolTimedOut => {
            DiagnosticCause::new("sqlx.pool_timed_out", "database connection pool timed out")
        }
        sqlx::Error::PoolClosed => {
            DiagnosticCause::new("sqlx.pool_closed", "database connection pool is closed")
        }
        sqlx::Error::WorkerCrashed => {
            DiagnosticCause::new("sqlx.worker_crashed", "database background worker crashed")
        }
        sqlx::Error::Migrate(migrate_error) => {
            migrate_diagnostic_cause_bounded(migrate_error, remaining - 1)
        }
        sqlx::Error::InvalidSavePointStatement => DiagnosticCause::new(
            "sqlx.invalid_savepoint",
            "invalid database savepoint statement",
        ),
        sqlx::Error::BeginFailed => {
            DiagnosticCause::new("sqlx.begin_failed", "database transaction failed to begin")
        }
        _ => DiagnosticCause::new("sqlx.other", "database operation failed"),
    }
}

fn configuration_diagnostic_cause(
    source: &(dyn std::error::Error + 'static),
    remaining: usize,
) -> DiagnosticCause {
    if let Some(failure) = source.downcast_ref::<SqlxFailure>() {
        return sqlx_diagnostic_cause_bounded(failure.native(), remaining - 1);
    }
    if let Some(error) = source.downcast_ref::<NonTransactionalMigration>() {
        return error.diagnostic_cause();
    }
    if let Some(error) = source.downcast_ref::<PgProfileError>() {
        return error.diagnostic_cause();
    }
    #[cfg(feature = "test-support")]
    {
        if let Some(error) = source.downcast_ref::<crate::test_support::LeaseDatabaseMismatch>() {
            return error.diagnostic_cause();
        }
        if let Some(error) = source.downcast_ref::<crate::test_support::AmbientHostAddress>() {
            return error.diagnostic_cause();
        }
    }
    DiagnosticCause::new("sqlx.configuration", "database configuration is invalid")
}

fn migrate_diagnostic_cause_bounded(
    error: &sqlx::migrate::MigrateError,
    remaining: usize,
) -> DiagnosticCause {
    use sqlx::migrate::MigrateError;
    if remaining == 0 {
        return DiagnosticCause::new("sqlx.migration_failed", "database migration failed");
    }
    match error {
        MigrateError::Execute(inner) => {
            let cause = sqlx_diagnostic_cause_bounded(inner, remaining - 1);
            DiagnosticCause::new(
                "sqlx.migration_failed",
                "database migration execution failed",
            )
            .with_sqlstate(cause.sqlstate)
            .with_migration(cause.migration)
        }
        MigrateError::ExecuteMigration(inner, version) => {
            let cause = sqlx_diagnostic_cause_bounded(inner, remaining - 1);
            DiagnosticCause::new(
                "sqlx.migration_failed",
                "database migration execution failed",
            )
            .with_sqlstate(cause.sqlstate)
            .with_migration(Some(*version))
        }
        MigrateError::Source(_) => DiagnosticCause::new(
            "sqlx.migration_source",
            "database migration source could not be resolved",
        ),
        MigrateError::VersionMissing(version) => DiagnosticCause::new(
            "sqlx.migration_version_missing",
            "applied database migration is missing from the release",
        )
        .with_migration(Some(*version)),
        MigrateError::VersionMismatch(version) => DiagnosticCause::new(
            "sqlx.migration_version_mismatch",
            "applied database migration checksum does not match the release",
        )
        .with_migration(Some(*version)),
        MigrateError::VersionNotPresent(version) => DiagnosticCause::new(
            "sqlx.migration_version_not_present",
            "requested database migration version is not present",
        )
        .with_migration(Some(*version)),
        MigrateError::VersionTooOld(version, _) => DiagnosticCause::new(
            "sqlx.migration_version_too_old",
            "database migration version is older than the latest applied migration",
        )
        .with_migration(Some(*version)),
        MigrateError::VersionTooNew(version, _) => DiagnosticCause::new(
            "sqlx.migration_version_too_new",
            "database migration version is newer than the latest applied migration",
        )
        .with_migration(Some(*version)),
        MigrateError::Dirty(version) => {
            DiagnosticCause::new("sqlx.migration_dirty", "database migration is marked dirty")
                .with_migration(Some(*version))
        }
        MigrateError::ForceNotSupported => DiagnosticCause::new(
            "sqlx.migration_force_not_supported",
            "database driver does not support force-dropping a database",
        ),
        #[allow(
            deprecated,
            reason = "exhaustively classify all sqlx 0.9 MigrateError variants"
        )]
        MigrateError::InvalidMixReversibleAndSimple => DiagnosticCause::new(
            "sqlx.migration_invalid_mix",
            "database migrations cannot mix reversible and simple formats",
        ),
        MigrateError::CreateSchemasNotSupported(_) => DiagnosticCause::new(
            "sqlx.migration_create_schemas_not_supported",
            "database driver does not support creating schemas during migration",
        ),
        MigrateError::SkipNotSupported() => DiagnosticCause::new(
            "sqlx.migration_skip_not_supported",
            "database driver does not support skipping migrations",
        ),
        _ => DiagnosticCause::new("sqlx.migration_failed", "database migration failed"),
    }
}
