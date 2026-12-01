use std::ffi::OsString;

/// Only names are inspected. Keep process reads at this boundary so native
/// options cannot silently inherit a routing override in an explicit-URL probe.
pub(crate) fn first_variable(predicate: impl Fn(&[u8]) -> bool) -> Option<OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .find(|name| predicate(name.as_encoded_bytes()))
}
