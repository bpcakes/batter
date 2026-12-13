use std::{num::NonZeroUsize, time::Duration};

use runlimit_core::{
    KeyHasher, PolicyId, QuotaPeriod, ScopeId,
    attempts::{
        AttemptAdmission, AttemptDenial, AttemptPolicy, AttemptPolicyError, AttemptSubject,
    },
};

use crate::{
    Clock,
    attempts::{MemoryAttemptLimiter, MemoryAttemptReceipt},
};

use super::ManualClock;

pub(crate) fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

pub(crate) fn build_policy(
    [initial, maximum, quiet, lease]: [u64; 4],
) -> Result<AttemptPolicy, AttemptPolicyError> {
    let period = |value| QuotaPeriod::new(ms(value)).unwrap();
    AttemptPolicy::new(
        PolicyId::new("auth").unwrap(),
        ScopeId::new("identifier").unwrap(),
        period(initial),
        period(maximum),
        period(quiet),
        period(lease),
    )
}

pub(crate) fn policy() -> AttemptPolicy {
    build_policy([10, 40, 100, 20]).unwrap()
}

pub(crate) fn user(policy: &AttemptPolicy) -> AttemptSubject<'_> {
    KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(policy, b"user")
}

pub(crate) fn with_clock(
    clock: &ManualClock,
    capacity: usize,
) -> MemoryAttemptLimiter<ManualClock> {
    MemoryAttemptLimiter::builder(NonZeroUsize::new(capacity).unwrap())
        .with_clock(clock.clone())
        .build()
}

#[track_caller]
pub(crate) fn admit<C: Clock>(
    limiter: &MemoryAttemptLimiter<C>,
    subject: AttemptSubject<'_>,
) -> MemoryAttemptReceipt {
    match limiter.admit(subject).unwrap() {
        AttemptAdmission::Admitted(receipt) => receipt,
        AttemptAdmission::Denied(denial) => panic!("unexpected denial {denial:?}"),
    }
}

#[track_caller]
pub(crate) fn assert_busy(
    limiter: &MemoryAttemptLimiter<ManualClock>,
    subject: AttemptSubject<'_>,
) {
    assert!(matches!(
        limiter.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
}
