mod command_impls;
mod lifecycle_impls;
mod operation_impls;
mod policy_impls;
mod service_impls;

use std::{convert::Infallible, fmt, io, sync::Arc};
use tokio::{sync::AcquireError, task::JoinError};

/// Validated 5-byte ASCII `[0-9A-Z]{5}` SQLSTATE syntax carrier.
///
/// Enforces SQLSTATE grammar (not provenance) and forbids direct construction:
/// ```compile_fail,E0423
/// use batter_core::SqlState;
/// let _ = SqlState(*b"bad!!");
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SqlState([u8; 5]);

impl SqlState {
    /// Parse an exact 5-byte ASCII `[0-9A-Z]{5}` SQLSTATE code, returning `None` otherwise.
    #[must_use]
    pub const fn parse(raw: &str) -> Option<Self> {
        let bytes = raw.as_bytes();
        if bytes.len() != 5 {
            return None;
        }
        let mut i = 0;
        while i < 5 {
            let byte = bytes[i];
            if !(byte.is_ascii_digit() || byte.is_ascii_uppercase()) {
                return None;
            }
            i += 1;
        }
        Some(Self([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]]))
    }

    /// Borrow the validated 5-character ASCII SQLSTATE string.
    #[must_use]
    pub const fn as_str(&self) -> &str {
        match std::str::from_utf8(&self.0) {
            Ok(code) => code,
            Err(_) => unreachable!(),
        }
    }

    /// Borrow the validated 5-byte ASCII representation.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 5] {
        &self.0
    }

    /// Borrow the 2-character SQLSTATE class prefix (e.g. `"23"` for `"23505"`).
    #[must_use]
    pub const fn class(&self) -> &str {
        let (prefix, _) = self.0.split_at(2);
        match std::str::from_utf8(prefix) {
            Ok(class) => class,
            Err(_) => unreachable!(),
        }
    }
}

impl AsRef<str> for SqlState {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for SqlState {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for SqlState {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<SqlState> for str {
    fn eq(&self, other: &SqlState) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<SqlState> for &str {
    fn eq(&self, other: &SqlState) -> bool {
        *self == other.as_str()
    }
}

impl fmt::Display for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SqlState").field(&self.as_str()).finish()
    }
}

/// Value-free diagnostic metadata extracted from a failure.
/// Carries trusted static `code`/`summary` labels (not sanitized at runtime),
/// plus optional syntax-validated [`SqlState`] and migration version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DiagnosticCause {
    /// Stable, low-cardinality static diagnostic code (trusted label).
    pub code: &'static str,
    /// Fixed static human-readable summary (trusted prose, never server/user text).
    pub summary: &'static str,
    /// Validated 5-ASCII-character SQLSTATE when a database error code applies.
    pub sqlstate: Option<SqlState>,
    /// Migration version number when a migration error applies.
    pub migration: Option<i64>,
}

impl DiagnosticCause {
    /// Construct a cause with no SQLSTATE or migration metadata.
    /// Callers must pass trusted static labels; inputs are not sanitized.
    #[must_use]
    pub const fn new(code: &'static str, summary: &'static str) -> Self {
        Self {
            code,
            summary,
            sqlstate: None,
            migration: None,
        }
    }

    /// Attach an optional validated SQLSTATE code.
    #[must_use]
    pub const fn with_sqlstate(mut self, sqlstate: Option<SqlState>) -> Self {
        self.sqlstate = sqlstate;
        self
    }

    /// Attach an optional migration version number.
    #[must_use]
    pub const fn with_migration(mut self, migration: Option<i64>) -> Self {
        self.migration = migration;
        self
    }
}

impl fmt::Display for DiagnosticCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.summary)?;
        match (self.sqlstate, self.migration) {
            (Some(sqlstate), Some(migration)) => {
                write!(f, " (sqlstate={sqlstate}, migration={migration})")
            }
            (Some(sqlstate), None) => write!(f, " (sqlstate={sqlstate})"),
            (None, Some(migration)) => write!(f, " (migration={migration})"),
            (None, None) => Ok(()),
        }
    }
}

/// Extract value-free diagnostic metadata from an error or failure.
/// Implementations must emit only trusted static labels and [`SqlState::parse`]-validated codes.
pub trait RedactedDiagnostic {
    /// Return the redacted structured diagnostic cause for this error.
    fn diagnostic_cause(&self) -> DiagnosticCause;
}

impl RedactedDiagnostic for DiagnosticCause {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        *self
    }
}

impl RedactedDiagnostic for dyn std::error::Error + Send + Sync + 'static {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new("error.opaque", "operation failed with an erased error")
    }
}

impl<T: RedactedDiagnostic + ?Sized> RedactedDiagnostic for &T {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        (**self).diagnostic_cause()
    }
}

impl<T: RedactedDiagnostic + ?Sized> RedactedDiagnostic for Box<T> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        (**self).diagnostic_cause()
    }
}

impl<T: RedactedDiagnostic + ?Sized> RedactedDiagnostic for Arc<T> {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        (**self).diagnostic_cause()
    }
}

impl RedactedDiagnostic for Infallible {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        match *self {}
    }
}

impl RedactedDiagnostic for io::Error {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        use io::ErrorKind;
        match self.kind() {
            ErrorKind::NotFound => DiagnosticCause::new("io.not_found", "I/O resource not found"),
            ErrorKind::PermissionDenied => {
                DiagnosticCause::new("io.permission_denied", "I/O permission denied")
            }
            ErrorKind::ConnectionRefused => {
                DiagnosticCause::new("io.connection_refused", "I/O connection refused")
            }
            ErrorKind::ConnectionReset => {
                DiagnosticCause::new("io.connection_reset", "I/O connection reset")
            }
            ErrorKind::ConnectionAborted => {
                DiagnosticCause::new("io.connection_aborted", "I/O connection aborted")
            }
            ErrorKind::NotConnected => {
                DiagnosticCause::new("io.not_connected", "I/O endpoint not connected")
            }
            ErrorKind::AddrInUse => {
                DiagnosticCause::new("io.addr_in_use", "network address already in use")
            }
            ErrorKind::AddrNotAvailable => {
                DiagnosticCause::new("io.addr_not_available", "network address not available")
            }
            ErrorKind::BrokenPipe => DiagnosticCause::new("io.broken_pipe", "I/O pipe broken"),
            ErrorKind::AlreadyExists => {
                DiagnosticCause::new("io.already_exists", "I/O resource already exists")
            }
            ErrorKind::WouldBlock => {
                DiagnosticCause::new("io.would_block", "I/O operation would block")
            }
            ErrorKind::InvalidInput => {
                DiagnosticCause::new("io.invalid_input", "I/O input is invalid")
            }
            ErrorKind::InvalidData => {
                DiagnosticCause::new("io.invalid_data", "I/O data is invalid")
            }
            ErrorKind::TimedOut => DiagnosticCause::new("io.timed_out", "I/O operation timed out"),
            ErrorKind::WriteZero => {
                DiagnosticCause::new("io.write_zero", "I/O write returned zero bytes")
            }
            ErrorKind::Interrupted => {
                DiagnosticCause::new("io.interrupted", "I/O operation was interrupted")
            }
            ErrorKind::UnexpectedEof => {
                DiagnosticCause::new("io.unexpected_eof", "I/O reached unexpected end of input")
            }
            _ => DiagnosticCause::new("io.error", "I/O operation failed"),
        }
    }
}

impl RedactedDiagnostic for JoinError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        if self.is_panic() {
            DiagnosticCause::new("task.panicked", "background task panicked")
        } else if self.is_cancelled() {
            DiagnosticCause::new("task.cancelled", "background task was cancelled")
        } else {
            DiagnosticCause::new("task.failed", "background task terminated abnormally")
        }
    }
}

impl RedactedDiagnostic for AcquireError {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        DiagnosticCause::new("semaphore.closed", "semaphore admission is closed")
    }
}

fn coordinator_cause(
    error: &JoinError,
    panic_code: &'static str,
    panic_summary: &'static str,
    fail_code: &'static str,
    fail_summary: &'static str,
) -> DiagnosticCause {
    if error.is_panic() {
        DiagnosticCause::new(panic_code, panic_summary)
    } else {
        DiagnosticCause::new(fail_code, fail_summary)
    }
}
