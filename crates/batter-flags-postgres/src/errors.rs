use batter_sqlx::{PgScopeFailure, PgSnapshotError, PgTransactionError, SqlxFailure};
use std::{error::Error, fmt};

/// Invalid construction input. Formatting never echoes input.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ValidationError;
impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid flags store configuration or request")
    }
}
impl Error for ValidationError {}
/// Redacted store failure with causes available via `source()`. Only
/// [`ErrorClass::CommitUnknown`] can follow a committed ordinary write. Migration failures of
/// any class may follow individually committed migrations.
pub struct StoreError(pub(crate) ErrorKind);
/// Stable failure category, without database messages or request contents.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ErrorClass {
    /// PostgreSQL older than 18.
    UnsupportedServer,
    /// Loading a standby cannot refresh authority.
    Standby,
    /// Installed flags schema is too old.
    SchemaRevision,
    /// A total operation deadline expired before commit. For
    /// [`PooledStore::migrate`](crate::PooledStore::migrate), a deadline while
    /// migrating can follow earlier migrations that committed.
    Deadline,
    /// Invalid persisted data.
    InvalidData,
    /// SQLx, acquisition, migration or boundary failure.
    Database,
    /// The caller interrupted an audited mutation before COMMIT. Nothing
    /// was written, even if the caller did not receive a rollback acknowledgement.
    Interrupted,
    /// A heartbeat, stop or prune may have committed without acknowledgement. The next
    /// heartbeat restates presence. An uncertain stop consumes the presence.
    CommitUnknown,
    /// The pool’s default search path resolves into `flags`, which could place the host ledger
    /// there. [`PooledStore::migrate`](crate::PooledStore::migrate) refused before applying
    /// migrations.
    SearchPath,
}
pub(crate) enum ErrorKind {
    Class(ErrorClass),
    SchemaBehind(i32),
    Sql(SqlxFailure),
    Transaction(PgTransactionError),
    Unconfirmed(PgTransactionError),
    Scope(Box<PgScopeFailure<StoreError>>),
    Snapshot(Box<PgSnapshotError<StoreError>>),
    Other(Box<dyn Error + Send + Sync>),
}
impl StoreError {
    /// A bounded diagnostic category; it never grants retry authority.
    pub fn class(&self) -> ErrorClass {
        match &self.0 {
            ErrorKind::Class(c) => *c,
            ErrorKind::SchemaBehind(_) => ErrorClass::SchemaRevision,
            ErrorKind::Unconfirmed(_) => ErrorClass::CommitUnknown,
            // Both interruption paths retire the connection before COMMIT, even if recovery or
            // rollback fails.
            ErrorKind::Scope(failure)
                if matches!(
                    failure.as_ref(),
                    batter_sqlx::PgScopeFailure::Recovery { application, .. }
                        if application.class() == ErrorClass::Interrupted
                ) =>
            {
                ErrorClass::Interrupted
            }
            ErrorKind::Other(other)
                if other
                    .downcast_ref::<crate::RollbackFailure>()
                    .is_some_and(|failure| {
                        failure.operation().class() == ErrorClass::Interrupted
                            || failure.cleanup().class() == ErrorClass::Interrupted
                    }) =>
            {
                ErrorClass::Interrupted
            }
            _ => ErrorClass::Database,
        }
    }
    /// Installed revision observed by a load that found an outdated schema, even if cleanup
    /// failed. Zero means no flags migration has run.
    pub fn installed_schema_revision(&self) -> Option<i32> {
        match &self.0 {
            ErrorKind::SchemaBehind(found) => Some(*found),
            ErrorKind::Snapshot(snapshot) => match snapshot.as_ref() {
                PgSnapshotError::Inspection(inspection)
                | PgSnapshotError::Cleanup { inspection, .. } => {
                    inspection.installed_schema_revision()
                }
                PgSnapshotError::Transaction(_) => None,
            },
            ErrorKind::Other(other) => other
                .downcast_ref::<crate::RollbackFailure>()
                .and_then(|failure| failure.operation().installed_schema_revision()),
            ErrorKind::Class(_)
            | ErrorKind::Sql(_)
            | ErrorKind::Transaction(_)
            | ErrorKind::Unconfirmed(_)
            | ErrorKind::Scope(_) => None,
        }
    }
    /// The SQLSTATE of the database error behind this failure, if one
    /// caused it: a code, never a message or detail.
    pub fn sqlstate(&self) -> Option<String> {
        let mut source: Option<&(dyn Error + 'static)> = Some(self);
        while let Some(error) = source {
            if let Some(sqlx::Error::Database(database)) = error.downcast_ref::<sqlx::Error>()
                && let Some(code) = database.code()
            {
                return Some(code.into_owned());
            }
            source = error.source();
        }
        None
    }

    pub(crate) fn schema_behind(found: i32) -> Self {
        Self(ErrorKind::SchemaBehind(found))
    }
    pub(crate) fn classified(class: ErrorClass) -> Self {
        Self(ErrorKind::Class(class))
    }
}
impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        Self(ErrorKind::Sql(e.into()))
    }
}
impl From<PgTransactionError> for StoreError {
    fn from(e: PgTransactionError) -> Self {
        Self(ErrorKind::Transaction(e))
    }
}
impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "flags store failed ({:?})", self.class())
    }
}
impl fmt::Debug for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.0 {
            ErrorKind::Class(_) | ErrorKind::SchemaBehind(_) => None,
            ErrorKind::Sql(e) => Some(e),
            ErrorKind::Transaction(e) | ErrorKind::Unconfirmed(e) => Some(e),
            ErrorKind::Scope(e) => Some(e.as_ref()),
            ErrorKind::Snapshot(e) => Some(e.as_ref()),
            ErrorKind::Other(e) => Some(e.as_ref()),
        }
    }
}
pub(crate) fn check_server(version: i32) -> Result<(), StoreError> {
    if version < 180_000 {
        Err(StoreError::classified(ErrorClass::UnsupportedServer))
    } else {
        Ok(())
    }
}
pub(crate) fn missing_schema(error: sqlx::Error) -> StoreError {
    match error.as_database_error().and_then(|e| e.code()) {
        Some(code) if code == "42P01" || code == "3F000" => StoreError::schema_behind(0),
        _ => StoreError::from(error),
    }
}

#[allow(
    clippy::fn_params_excessive_bools,
    reason = "private injected PostgreSQL pg_is_in_recovery scalar, not a public policy flag"
)]
pub(crate) fn check_primary(recovery: bool) -> Result<(), StoreError> {
    if recovery {
        Err(StoreError::classified(ErrorClass::Standby))
    } else {
        Ok(())
    }
}
