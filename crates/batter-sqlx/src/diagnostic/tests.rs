mod fallback_cases;
mod review_cases;
mod wrappers;

use super::{migrate_diagnostic_cause, sqlx_diagnostic_cause};
use crate::{NonTransactionalMigration, PgSessionProfile, PgSessionTimeouts, SqlxFailure};
use batter_core::{DiagnosticCause, RedactedDiagnostic, SqlState};
use sqlx::{error::DatabaseError, migrate::MigrateError};
use std::{borrow::Cow, error::Error as StdError, fmt, io};

pub(super) const SECRET: &str = "secret-sql-value-8c3d";

#[derive(Debug)]
struct FakeDbError {
    code: Option<String>,
    message: String,
    constraint: Option<String>,
}

impl FakeDbError {
    fn new(code: Option<&str>) -> Self {
        Self {
            code: code.map(ToOwned::to_owned),
            message: format!("ERROR: duplicate key value violates {SECRET}"),
            constraint: Some(format!("constraint_{SECRET}")),
        }
    }
}

impl fmt::Display for FakeDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for FakeDbError {}

impl DatabaseError for FakeDbError {
    fn message(&self) -> &str {
        &self.message
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        self.code.as_deref().map(Cow::Borrowed)
    }

    fn constraint(&self) -> Option<&str> {
        self.constraint.as_deref()
    }

    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

pub(super) fn db_error(code: Option<&str>) -> sqlx::Error {
    sqlx::Error::Database(Box::new(FakeDbError::new(code)))
}

pub(super) fn assert_redacted(cause: DiagnosticCause) {
    let rendered = format!("{cause} {cause:?}");
    assert!(
        !rendered.contains(SECRET),
        "secret leaked into diagnostic cause: {rendered}"
    );
}

#[test]
fn sqlx_database_error_validates_sqlstate_and_redacts_server_text() {
    let valid = SqlxFailure::from(db_error(Some("23505"))).diagnostic_cause();
    assert_eq!(valid.code, "sqlx.database_error", "expected database code");
    assert_eq!(
        valid.sqlstate,
        SqlState::parse("23505"),
        "expected validated SQLSTATE"
    );
    assert_eq!(valid.migration, None, "non-migration has no version");
    assert_redacted(valid);

    for bad in [
        None,
        Some(""),
        Some("2350"),
        Some("42p01"),
        Some("235\n5"),
        Some(SECRET),
    ] {
        let cause = sqlx_diagnostic_cause(&db_error(bad));
        assert_eq!(cause.code, "sqlx.database_error", "expected database code");
        assert_eq!(
            cause.sqlstate, None,
            "invalid SQLSTATE {bad:?} must be dropped"
        );
        assert_redacted(cause);
    }
}

#[test]
fn all_sqlx_error_variants_redact_secrets_and_classify_accurately() {
    let cases: Vec<(sqlx::Error, &'static str)> = vec![
        (
            sqlx::Error::Configuration(io::Error::other(format!("postgres://u:{SECRET}@h")).into()),
            "sqlx.configuration",
        ),
        (
            sqlx::Error::InvalidArgument(format!("bad {SECRET}")),
            "sqlx.invalid_argument",
        ),
        (
            sqlx::Error::Io(io::Error::other(format!("io {SECRET}"))),
            "sqlx.io",
        ),
        (
            sqlx::Error::Tls(io::Error::other(format!("tls {SECRET}")).into()),
            "sqlx.tls",
        ),
        (
            sqlx::Error::Protocol(format!("proto {SECRET}")),
            "sqlx.protocol",
        ),
        (sqlx::Error::RowNotFound, "sqlx.row_not_found"),
        (
            sqlx::Error::TypeNotFound {
                type_name: format!("type_{SECRET}"),
            },
            "sqlx.type_not_found",
        ),
        (
            sqlx::Error::ColumnIndexOutOfBounds { index: 9, len: 2 },
            "sqlx.column_index_out_of_bounds",
        ),
        (
            sqlx::Error::ColumnNotFound(format!("col_{SECRET}")),
            "sqlx.column_not_found",
        ),
        (
            sqlx::Error::ColumnDecode {
                index: format!("col_{SECRET}"),
                source: io::Error::other(format!("decode {SECRET}")).into(),
            },
            "sqlx.column_decode",
        ),
        (
            sqlx::Error::Encode(io::Error::other(format!("encode {SECRET}")).into()),
            "sqlx.encode",
        ),
        (
            sqlx::Error::Decode(io::Error::other(format!("decode {SECRET}")).into()),
            "sqlx.decode",
        ),
        (
            sqlx::Error::AnyDriverError(io::Error::other(format!("any {SECRET}")).into()),
            "sqlx.any_driver",
        ),
        (sqlx::Error::PoolTimedOut, "sqlx.pool_timed_out"),
        (sqlx::Error::PoolClosed, "sqlx.pool_closed"),
        (sqlx::Error::WorkerCrashed, "sqlx.worker_crashed"),
        (
            sqlx::Error::InvalidSavePointStatement,
            "sqlx.invalid_savepoint",
        ),
        (sqlx::Error::BeginFailed, "sqlx.begin_failed"),
    ];

    for (error, expected_code) in cases {
        let cause = SqlxFailure::from(error).diagnostic_cause();
        assert_eq!(
            cause.code, expected_code,
            "unexpected code for {expected_code}"
        );
        assert_redacted(cause);
    }
}

#[test]
fn configuration_unwraps_known_sentinels_and_bounds_nesting() {
    let wrapped_db =
        sqlx::Error::Configuration(Box::new(SqlxFailure::from(db_error(Some("42501")))));
    let cause = sqlx_diagnostic_cause(&wrapped_db);
    assert_eq!(cause.code, "sqlx.database_error", "unwrapped SqlxFailure");
    assert_eq!(
        cause.sqlstate,
        SqlState::parse("42501"),
        "preserved SQLSTATE through hook wrapper"
    );
    assert_redacted(cause);

    let no_tx = sqlx::Error::Configuration(Box::new(NonTransactionalMigration {}));
    assert_eq!(
        sqlx_diagnostic_cause(&no_tx).code,
        "sqlx.non_transactional_migration",
        "recognized NonTransactionalMigration"
    );

    let profile_err = PgSessionProfile::new(
        "",
        "role",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect_err("empty login must fail profile validation");
    let expected_msg = profile_err.to_string();
    let profile = sqlx::Error::Configuration(Box::new(profile_err));
    let profile_cause = sqlx_diagnostic_cause(&profile);
    assert_eq!(
        profile_cause.code, "sqlx.profile_error",
        "recognized profile error"
    );
    assert_eq!(
        profile_cause.summary, expected_msg,
        "kept static profile summary"
    );

    let mut deeply_nested = db_error(Some("23505"));
    for _ in 0..20 {
        deeply_nested = sqlx::Error::Configuration(Box::new(SqlxFailure::from(deeply_nested)));
    }
    let bounded = sqlx_diagnostic_cause(&deeply_nested);
    assert_eq!(bounded.code, "sqlx.other", "depth bound terminates safely");
}

#[test]
fn migrate_error_extracts_version_sqlstate_and_redacts_secrets() {
    let exec_migration = MigrateError::ExecuteMigration(db_error(Some("42501")), 202609090001);
    let cause = migrate_diagnostic_cause(&exec_migration);
    assert_eq!(cause.code, "sqlx.migration_failed", "migration failed code");
    assert_eq!(
        cause.sqlstate,
        SqlState::parse("42501"),
        "preserved SQLSTATE"
    );
    assert_eq!(cause.migration, Some(202609090001), "preserved version");
    assert_redacted(cause);

    let via_sqlx =
        SqlxFailure::from(sqlx::Error::Migrate(Box::new(exec_migration))).diagnostic_cause();
    assert_eq!(via_sqlx, cause, "SqlxFailure delegates MigrateError");

    let exec_plain = MigrateError::Execute(db_error(Some("55P03")));
    let exec_cause = migrate_diagnostic_cause(&exec_plain);
    assert_eq!(exec_cause.code, "sqlx.migration_failed", "execute code");
    assert_eq!(
        exec_cause.sqlstate,
        SqlState::parse("55P03"),
        "execute SQLSTATE"
    );
    assert_eq!(exec_cause.migration, None, "execute has no version");

    let versioned = [
        (
            MigrateError::VersionMissing(11),
            "sqlx.migration_version_missing",
            11,
        ),
        (
            MigrateError::VersionMismatch(12),
            "sqlx.migration_version_mismatch",
            12,
        ),
        (
            MigrateError::VersionNotPresent(13),
            "sqlx.migration_version_not_present",
            13,
        ),
        (
            MigrateError::VersionTooOld(14, 20),
            "sqlx.migration_version_too_old",
            14,
        ),
        (
            MigrateError::VersionTooNew(15, 10),
            "sqlx.migration_version_too_new",
            15,
        ),
        (MigrateError::Dirty(16), "sqlx.migration_dirty", 16),
    ];
    for (error, code, version) in versioned {
        let c = migrate_diagnostic_cause(&error);
        assert_eq!(c.code, code, "expected {code}");
        assert_eq!(c.migration, Some(version), "expected migration {version}");
        assert_redacted(c);
    }

    let source = MigrateError::Source(io::Error::other(format!("/private/{SECRET}")).into());
    let source_cause = migrate_diagnostic_cause(&source);
    assert_eq!(source_cause.code, "sqlx.migration_source", "source code");
    assert_redacted(source_cause);

    let schemas = MigrateError::CreateSchemasNotSupported(format!("driver_{SECRET}"));
    let schemas_cause = migrate_diagnostic_cause(&schemas);
    assert_eq!(
        schemas_cause.code, "sqlx.migration_create_schemas_not_supported",
        "schemas code"
    );
    assert_redacted(schemas_cause);
}
