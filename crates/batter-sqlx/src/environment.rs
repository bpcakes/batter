use std::{ffi::OsString, path::PathBuf};

/// Process environment seam for SQLx URL admission and silent `.pgpass` lookup.
/// Keeps every direct environment read in this crate at one audited boundary.
pub(crate) fn first_variable(predicate: impl Fn(&[u8]) -> bool) -> Option<OsString> {
    find_entry(|name| predicate(name)).map(|(name, _)| name)
}

/// Look up a single environment variable's value at the SQLx seam.
pub(crate) fn variable_os(expected: &[u8]) -> Option<OsString> {
    find_entry(|name| name == expected).map(|(_, value)| value)
}

fn find_entry(predicate: impl Fn(&[u8]) -> bool) -> Option<(OsString, OsString)> {
    std::env::vars_os().find(|(name, _)| predicate(name.as_encoded_bytes()))
}

/// Resolve the user's home directory for `.pgpass` fallback, matching
/// `sqlx-postgres 0.9.1`'s default passfile discovery without emitting SQLx's
/// tracing diagnostics.
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}
