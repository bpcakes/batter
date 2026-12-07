// URL clients strip `.` and `..` segments before sending; encode them as `~.` / `~..` (`~` is invalid in keys).

pub(super) fn reconciliation_path(key: &str) -> String {
    match key {
        "." | ".." => format!("/delivery-commands/~{key}"),
        _ => format!("/delivery-commands/{key}"),
    }
}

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
        assert_eq!(lookup_key("."), ".", "a literal dot");
        assert_eq!(lookup_key(".."), "..", "a literal double dot");
    }
}
