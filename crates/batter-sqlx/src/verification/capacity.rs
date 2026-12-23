/// A fixed limit of verification at least half used. Verification fails closed
/// past the limit, so an application should raise an alarm on this first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapacityUse {
    /// What the limit counts (a fixed label).
    pub resource: &'static str,
    /// How many of them this verification used.
    pub used: usize,
    /// The most a verification accepts.
    pub limit: usize,
}

impl CapacityUse {
    pub(super) fn at_half(resource: &'static str, used: usize, limit: usize) -> Option<Self> {
        (used.saturating_mul(2) >= limit).then_some(Self {
            resource,
            used,
            limit,
        })
    }

    pub(super) fn migration_history(rows: usize) -> Option<Self> {
        Self::at_half(
            "migration history rows",
            rows,
            super::policy::MAX_MIGRATION_LEDGER_ROWS,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_reported_from_half_of_it() {
        assert_eq!(CapacityUse::at_half("rows", 4_999, 10_000), None);
        assert_eq!(
            CapacityUse::at_half("rows", 5_000, 10_000),
            Some(CapacityUse {
                resource: "rows",
                used: 5_000,
                limit: 10_000,
            })
        );
    }
}
