use std::{fmt, sync::Arc};

use thiserror::Error;

/// Validated schema holding a limiter's tables; every transaction checks that it exists,
/// the role has `USAGE`, and `PUBLIC` lacks `CREATE` before pinning `search_path`.
/// Names are 1..=63 bytes, non-NUL, case-sensitive, and not reserved (`pg_*`, `$user`).
///
/// ```
/// use runlimit_postgres::PostgresSchema;
///
/// let schema = PostgresSchema::new("quotas")?;
/// assert_eq!(schema.name(), "quotas");
/// assert!(PostgresSchema::new("pg_catalog").is_err());
/// # Ok::<(), runlimit_postgres::PostgresSchemaError>(())
/// ```
#[derive(Clone, Eq, PartialEq)]
pub struct PostgresSchema(Arc<Names>);

#[derive(Eq, PartialEq)]
struct Names {
    name: String,
    quoted: String,
    search_path: String,
}

impl PostgresSchema {
    /// Validates `name` as a limiter schema. Returns [`PostgresSchemaError::InvalidIdentifier`]
    /// or [`PostgresSchemaError::Reserved`] on invalid or reserved names.
    ///
    /// # Errors
    ///
    /// Returns [`PostgresSchemaError::InvalidIdentifier`] or [`PostgresSchemaError::Reserved`] on invalid names.
    pub fn new(name: impl Into<String>) -> Result<Self, PostgresSchemaError> {
        let name = name.into();
        if name.is_empty() || name.len() > 63 || name.contains('\0') {
            return Err(PostgresSchemaError::InvalidIdentifier);
        }
        if name.starts_with("pg_") || name == "information_schema" || name == "$user" {
            return Err(PostgresSchemaError::Reserved);
        }
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let search_path = format!("{quoted}, pg_temp");
        Ok(Self(Arc::new(Names {
            name,
            quoted,
            search_path,
        })))
    }

    /// The schema's name, unquoted.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub(crate) fn quoted(&self) -> &str {
        &self.0.quoted
    }

    pub(crate) fn search_path(&self) -> &str {
        &self.0.search_path
    }
}

impl fmt::Debug for PostgresSchema {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("PostgresSchema")
            .field(&self.0.name)
            .finish()
    }
}

/// A schema name [`PostgresSchema::new`] rejects.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum PostgresSchemaError {
    /// The name is empty, longer than 63 bytes or contains NUL.
    #[error("PostgreSQL schema name must be 1 to 63 bytes without NUL")]
    InvalidIdentifier,
    /// The name is `pg_*`, `information_schema` or `$user`, which a limiter
    /// must not own or which `search_path` expands.
    #[error("PostgreSQL limiter schema must be an ordinary schema")]
    Reserved,
}

/// Why an operation refused the limiter's schema before doing any work.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum SchemaPolicyError {
    /// The schema does not exist.
    #[error("the limiter schema does not exist")]
    Missing,
    /// The limiter's role does not hold `USAGE` on the schema.
    #[error("the limiter role lacks USAGE on the limiter schema")]
    UsageDenied,
    /// `PUBLIC` holds `CREATE` on the schema; run `REVOKE CREATE ON SCHEMA <schema> FROM PUBLIC`.
    #[error("PUBLIC may create objects in the limiter schema")]
    PublicCreateAllowed,
}

#[cfg(test)]
pub(crate) fn unit_test_schema() -> PostgresSchema {
    PostgresSchema::new("runlimit_unit").expect("a valid schema name")
}

#[cfg(test)]
mod tests {
    use super::{PostgresSchema, PostgresSchemaError};

    #[test]
    fn a_schema_is_quoted_and_pinned_ahead_of_pg_temp() {
        let schema = PostgresSchema::new("Quotas \"v1\", $user").unwrap();
        assert_eq!(schema.name(), "Quotas \"v1\", $user");
        assert_eq!(schema.quoted(), "\"Quotas \"\"v1\"\", $user\"");
        assert_eq!(
            schema.search_path(),
            "\"Quotas \"\"v1\"\", $user\", pg_temp"
        );
    }

    #[test]
    fn invalid_and_reserved_names_are_rejected() {
        let long = "x".repeat(64);
        for name in ["", "a\0b", long.as_str()] {
            assert_eq!(
                PostgresSchema::new(name),
                Err(PostgresSchemaError::InvalidIdentifier),
                "{name:?}"
            );
        }
        assert!(PostgresSchema::new("x".repeat(63)).is_ok());
        for name in [
            "pg_catalog",
            "pg_temp",
            "pg_toast",
            "information_schema",
            "$user",
        ] {
            assert_eq!(
                PostgresSchema::new(name),
                Err(PostgresSchemaError::Reserved),
                "{name}"
            );
        }
    }
}
