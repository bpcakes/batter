//! An idempotency key as the last segment of its lookup path.
//!
//! URL clients remove the dot segments `.` and `..` before they send a
//! request, literal or percent-encoded, so those two valid keys are written
//! `~.` and `~..` instead. `~` never occurs in a valid key, so the written form
//! is unambiguous and every valid key round-trips through the lookup route.

/// The key lookup path a response advertises for `key`.
pub(super) fn reconciliation_path(key: &str) -> String {
    match key {
        "." | ".." => format!("/delivery-commands/~{key}"),
        _ => format!("/delivery-commands/{key}"),
    }
}

/// The key that a lookup path's last segment names.
pub(super) fn lookup_key(segment: &str) -> &str {
    match segment {
        "~." => ".",
        "~.." => "..",
        _ => segment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_valid_key_survives_dot_segment_removal() {
        for key in [".", "..", "...", ".a", "a.", "a..b", "-", "key:1", "x_y"] {
            let path = reconciliation_path(key);
            let segment = path.rsplit('/').next().unwrap();
            assert!(
                !matches!(segment, "." | ".."),
                "{path} ends in a dot segment"
            );
            assert_eq!(lookup_key(segment), key, "{path} does not round-trip");
        }
    }

    #[test]
    fn literal_dot_segments_still_name_their_keys() {
        // A client that does not normalize paths keeps reaching the same key.
        assert_eq!(lookup_key("."), ".", "a literal dot");
        assert_eq!(lookup_key(".."), "..", "a literal double dot");
    }
}
