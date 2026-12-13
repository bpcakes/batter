use std::time::Duration;

use runlimit_core::{Allowance, Capacity, QuotaDenial, SubjectKey};

pub(crate) fn capacity(value: u64) -> Capacity {
    Capacity::new(value).expect("test capacity is valid")
}

pub(crate) fn allowance(
    capacity_value: u64,
    available: u64,
    replenishes_after: Duration,
) -> Allowance {
    Allowance::new(capacity(capacity_value), available, replenishes_after)
        .expect("test allowance is valid")
}

pub(crate) fn quota(capacity_value: u64, retry_after: Duration) -> QuotaDenial {
    QuotaDenial::new(capacity(capacity_value), retry_after)
}

pub(crate) fn key(value: u8) -> SubjectKey {
    SubjectKey::from_digest([value; 32])
}
