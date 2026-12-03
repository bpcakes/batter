use std::sync::atomic::{AtomicU64, Ordering};

static DATABASE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A single lowercase ASCII SQL identifier. CREATE, catalog observation and
/// DROP all use its exact bytes. Only free-form inputs undergo normalization.
#[derive(Clone)]
pub(super) struct DatabaseName(String);

impl DatabaseName {
    pub(super) fn generate(prefix: &str) -> Self {
        let prefix = sanitize_identifier(prefix);
        let prefix = &prefix[..prefix.len().min(24)];
        let index = DATABASE_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(format!("{prefix}_{}_{index}", std::process::id()))
    }

    pub(super) fn from_input(input: &str) -> Self {
        if input.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && input
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            Self(input.to_owned())
        } else {
            Self(sanitize_identifier(input))
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

fn sanitize_identifier(input: &str) -> String {
    let mut normalized = String::with_capacity(input.len() + 3);

    for ch in input.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '_' {
            ch.to_ascii_lowercase()
        } else {
            '_'
        };

        if mapped != '_' || !normalized.ends_with('_') {
            normalized.push(mapped);
        }
    }

    if normalized.is_empty() {
        normalized.push_str("db");
    }
    if normalized
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        normalized.insert_str(0, "db_");
    }

    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_based_cleanup_accepts_generated_identifiers_verbatim() {
        for prefix in ["fixture_", "fixture-", "abcdefghijklmnopqrstuvw_extra"] {
            let name = DatabaseName::generate(prefix);
            assert!(name.as_str().contains("__"));
            assert_eq!(
                DatabaseName::from_input(name.as_str()).as_str(),
                name.as_str()
            );
        }
        assert_eq!(
            DatabaseName::from_input("1 / Example").as_str(),
            "db_1_example"
        );
    }
}
