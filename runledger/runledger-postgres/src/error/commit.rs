use std::fmt;

/// An owned transaction whose `COMMIT` did not confirm success.
/// Outcome is unknown (commit or rollback may have occurred) and never authorizes replay.
/// Verify state independently; formatting omits raw SQLx diagnostics to protect secrets.
///
/// ```
/// use runledger_postgres::Error;
/// fn outcome_is_unknown(error: &Error) -> bool {
///     match error {
///         Error::CommitUnconfirmed(_) => true,
///         Error::RollbackFailure(_)
///         | Error::QueryError(_)
///         | Error::ConfigError(_)
///         | Error::ConnectionError(_)
///         | Error::MigrationError(_) => false,
///     }
/// }
/// ```
pub struct CommitUnconfirmed {
    operation: &'static str,
    source: sqlx::Error,
}

impl CommitUnconfirmed {
    pub const CODE: &'static str = "db.transaction_commit_unconfirmed";
    /// Client-safe message; it does not claim that the operation failed.
    pub const CLIENT_MESSAGE: &'static str = "Database transaction commit was not confirmed.";

    pub(crate) fn new(operation: &'static str, source: sqlx::Error) -> Self {
        Self { operation, source }
    }

    #[must_use]
    pub fn operation(&self) -> &str {
        self.operation
    }

    #[must_use]
    pub fn sqlx_error(&self) -> &sqlx::Error {
        &self.source
    }

    /// SQLSTATE reported with the commit error, when the server answered at all.
    /// A deferred-constraint SQLSTATE here is diagnostic evidence only.
    #[must_use]
    pub fn sqlstate(&self) -> Option<String> {
        self.source
            .as_database_error()
            .and_then(|error| error.code().map(|code| code.into_owned()))
    }
}

impl fmt::Debug for CommitUnconfirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommitUnconfirmed")
            .field("operation", &self.operation)
            .field("sqlstate", &self.sqlstate())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for CommitUnconfirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "transaction commit was not confirmed: {}",
            self.operation
        )
    }
}

impl std::error::Error for CommitUnconfirmed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(test)]
mod tests {
    use crate::Error;
    use std::error::Error as _;

    #[test]
    fn commit_unconfirmed_retains_source_without_formatting_it() {
        let error = Error::commit_unconfirmed(
            "commit test operation",
            sqlx::Error::Protocol("private commit".into()),
        );
        let formatted = format!("{error:?} {error}");
        assert!(!formatted.contains("private"));
        assert!(formatted.contains("commit test operation"));
        let Error::CommitUnconfirmed(unconfirmed) = &error else {
            panic!("commit failures are a top-level outcome");
        };
        assert_eq!(unconfirmed.operation(), "commit test operation");
        assert_eq!(unconfirmed.sqlstate(), None);
        let original = error
            .source()
            .expect("unconfirmed commit")
            .source()
            .expect("retained SQLx source")
            .downcast_ref::<sqlx::Error>()
            .expect("original concrete SQLx error");
        assert!(matches!(original, sqlx::Error::Protocol(value) if value == "private commit"));
    }
}
