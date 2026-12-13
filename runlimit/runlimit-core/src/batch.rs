use std::collections::{HashMap, hash_map::Entry};

use thiserror::Error;

use crate::{Check, QuotaMode, RateLimitPolicy};

/// Validates an atomic batch is non-empty, at most `maximum` checks, uniform in quota
/// mode, and free of duplicate counter keys, returning `BatchError` otherwise.
///
/// # Errors
///
/// Returns [`BatchError`] if empty, over `maximum`, mixed-mode, or containing duplicate keys.
pub fn validate_batch<P: RateLimitPolicy>(
    checks: &[Check<'_, P>],
    maximum: usize,
) -> Result<(), BatchError> {
    let Some(first) = checks.first() else {
        return Err(BatchError::EmptyBatch);
    };
    if checks.len() > maximum {
        return Err(BatchError::BatchTooLarge {
            actual: checks.len(),
            maximum,
        });
    }

    let first_mode = first.policy().quota_mode();
    let mut first_indices = HashMap::with_capacity(checks.len());
    for (duplicate_index, check) in checks.iter().enumerate() {
        if check.policy().quota_mode() != first_mode {
            return Err(BatchError::MixedQuotaModes {
                first: first_mode,
                index: duplicate_index,
                actual: check.policy().quota_mode(),
            });
        }
        match first_indices.entry(check.counter_key()) {
            Entry::Vacant(entry) => {
                entry.insert(duplicate_index);
            }
            Entry::Occupied(entry) => {
                return Err(BatchError::DuplicateKey {
                    first_index: *entry.get(),
                    duplicate_index,
                });
            }
        }
    }

    Ok(())
}

/// A backend-independent invalid atomic batch.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum BatchError {
    /// The batch contained no checks; rejected to fail closed instead of admitting unchecked.
    #[error("batch must contain at least one check")]
    EmptyBatch,
    /// The batch included the same logical counter more than once.
    #[error("batch check at index {duplicate_index} duplicates the counter at index {first_index}")]
    DuplicateKey {
        /// Index of the first occurrence in caller order.
        first_index: usize,
        /// Index of the repeated occurrence in caller order.
        duplicate_index: usize,
    },
    /// The batch contained more checks than the backend's configured maximum.
    #[error("batch has {actual} checks but the configured maximum is {maximum}")]
    BatchTooLarge {
        /// Submitted check count.
        actual: usize,
        /// Configured maximum.
        maximum: usize,
    },
    /// The batch mixed enforced and shadow quota policies (shadow policies must be checked
    /// separately from atomic enforced batches).
    #[error(
        "batch policy at index {index} uses quota mode {actual:?}, which differs from the first policy's {first:?} mode"
    )]
    MixedQuotaModes {
        /// Quota mode of the first input policy.
        first: QuotaMode,
        /// Index of the first input with a different mode.
        index: usize,
        /// Quota mode at `index`.
        actual: QuotaMode,
    },
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{BatchError, validate_batch};
    use crate::{Check, FixedWindowPolicy, PolicyId, QuotaMode, ScopeId, SubjectKey};

    fn policy(id: &str) -> FixedWindowPolicy {
        FixedWindowPolicy::new(
            PolicyId::new(id).unwrap(),
            ScopeId::new("client").unwrap(),
            10,
            Duration::from_mins(1),
        )
        .unwrap()
    }

    fn subject(byte: u8) -> SubjectKey {
        SubjectKey::from_digest([byte; 32])
    }

    #[test]
    fn accepts_distinct_batches_and_rejects_empty_ones() {
        let first_policy = policy("auth.alpha");
        let second_policy = policy("auth.beta");
        let checks = [
            Check::new(subject(1).bind(&first_policy)),
            Check::new(subject(1).bind(&second_policy)),
            Check::new(subject(2).bind(&first_policy)),
        ];

        assert_eq!(
            validate_batch::<FixedWindowPolicy>(&[], 0),
            Err(BatchError::EmptyBatch)
        );
        assert_eq!(
            validate_batch::<FixedWindowPolicy>(&[], 32),
            Err(BatchError::EmptyBatch)
        );
        assert_eq!(validate_batch(&checks, checks.len()), Ok(()));
    }

    #[test]
    fn reports_the_first_duplicate_in_caller_order() {
        let alpha = policy("auth.alpha");
        let beta = policy("auth.beta");
        let checks = [
            Check::new(subject(1).bind(&beta)),
            Check::new(subject(1).bind(&beta)),
            Check::new(subject(2).bind(&alpha)),
            Check::new(subject(2).bind(&alpha)),
        ];

        assert_eq!(
            validate_batch(&checks, checks.len()),
            Err(BatchError::DuplicateKey {
                first_index: 0,
                duplicate_index: 1,
            })
        );
    }

    #[test]
    fn batch_size_error_takes_precedence_over_duplicate_detection() {
        let policy = policy("auth.alpha");
        let checks = [
            Check::new(subject(1).bind(&policy)),
            Check::new(subject(1).bind(&policy)),
        ];

        assert_eq!(
            validate_batch(&checks, 1),
            Err(BatchError::BatchTooLarge {
                actual: 2,
                maximum: 1,
            })
        );
    }

    #[test]
    fn rejects_mixed_enforcement_modes_before_duplicate_detection() {
        let enforced = policy("auth.alpha");
        let shadow = policy("auth.beta").with_quota_mode(QuotaMode::Shadow);
        let checks = [
            Check::new(subject(1).bind(&enforced)),
            Check::new(subject(2).bind(&shadow)),
            Check::new(subject(1).bind(&enforced)),
        ];

        assert_eq!(
            validate_batch(&checks, checks.len()),
            Err(BatchError::MixedQuotaModes {
                first: QuotaMode::Enforce,
                index: 1,
                actual: QuotaMode::Shadow,
            })
        );
    }
}
