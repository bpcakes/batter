use std::{error::Error, fmt};

/// Diagnostic categories only; none authorizes replay or determines commit state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureClass {
    /// Pool closed or acquisition timed out. Not an operation deadline.
    PoolUnavailable,
    /// I/O, TLS or protocol failure; external effects may have occurred.
    Transport,
    /// A native database response; inspect the cause for application policy.
    Database,
    /// Configuration, decoding, missing data or another native error.
    Other,
}

/// Redacted wrapper around `sqlx::Error` whose `Debug`/`Display` omit SQL, credentials, and
/// server messages; [`Self::native`] and `source` retain the cause without authorizing retry.
pub struct SqlxFailure(sqlx::Error);

impl SqlxFailure {
    /// Inspect the original cause in a trusted context.
    pub fn native(&self) -> &sqlx::Error {
        &self.0
    }

    /// Recover the original native error without string conversion.
    pub fn into_native(self) -> sqlx::Error {
        self.0
    }

    /// Conservatively categorize the native variant, never its error text.
    pub fn class(&self) -> FailureClass {
        match self.0 {
            sqlx::Error::PoolClosed | sqlx::Error::PoolTimedOut => FailureClass::PoolUnavailable,
            sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => {
                FailureClass::Transport
            }
            sqlx::Error::Database(_) => FailureClass::Database,
            _ => FailureClass::Other,
        }
    }
}

impl From<sqlx::Error> for SqlxFailure {
    fn from(error: sqlx::Error) -> Self {
        Self(error)
    }
}

impl fmt::Display for SqlxFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PostgreSQL operation failed")
    }
}

impl fmt::Debug for SqlxFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for SqlxFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}
