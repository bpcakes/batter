//! Reading what the statement that opens a transaction or a migration found.

use sqlx::{PgConnection, Row, postgres::PgRow};

use crate::{PostgresSchema, SchemaPolicyError, statements::session::PIN_SESSION_SQL};

/// Checks the limiter's schema on a migration's connection and, when it
/// passes, pins the session's `search_path` to it for the migrator's
/// several transactions.
pub(crate) async fn pin_session(
    connection: &mut PgConnection,
    schema: &PostgresSchema,
) -> Result<SchemaCheck, sqlx::Error> {
    let row = PIN_SESSION_SQL
        .query()
        .bind(schema.search_path())
        .bind(schema.quoted())
        .0
        .fetch_one(connection)
        .await?;
    SchemaCheck::read(&row, schema)
}

/// What the statement that opens a transaction or a migration found.
pub(crate) enum SchemaCheck {
    /// Every check passed and `search_path` now names only the schema.
    Pinned,
    /// A check failed, so `search_path` was left as it was.
    Refused(SchemaPolicyError),
    /// Every check passed, yet the pin reported another value.
    NotPinned,
}

impl SchemaCheck {
    /// Reads the row of `OPEN_TRANSACTION_SQL` or `PIN_SESSION_SQL`.
    pub(crate) fn read(row: &PgRow, schema: &PostgresSchema) -> Result<Self, sqlx::Error> {
        let missing: bool = row.try_get("schema_missing")?;
        let has_usage: bool = row.try_get("has_usage")?;
        let public_can_create: bool = row.try_get("public_can_create")?;
        let pinned_path: Option<String> = row.try_get("pinned_path")?;
        Ok(if missing {
            Self::Refused(SchemaPolicyError::Missing)
        } else if !has_usage {
            Self::Refused(SchemaPolicyError::UsageDenied)
        } else if public_can_create {
            Self::Refused(SchemaPolicyError::PublicCreateAllowed)
        } else if pinned_path.as_deref() == Some(schema.search_path()) {
            Self::Pinned
        } else {
            Self::NotPinned
        })
    }
}
