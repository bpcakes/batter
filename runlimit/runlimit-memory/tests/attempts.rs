//! Deterministic lifecycle and bounded-storage tests for outcome-aware attempts.

#[path = "../src/test_support/clock.rs"]
mod clock;
#[path = "../src/test_support/attempts.rs"]
mod fixtures;

use std::{
    num::NonZeroUsize,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use clock::ManualClock;
use fixtures::{admit, assert_busy, build_policy, ms, policy, user, with_clock};
use runlimit_core::{
    KeyHasher,
    attempts::{
        AttemptAdmission, AttemptCompletionResult, AttemptDenial, AttemptOutcome,
        AttemptPolicyError,
    },
};
use runlimit_memory::{
    Clock,
    attempts::{self, MemoryAttemptError, MemoryAttemptLimiter, MemoryAttemptReceipt},
};

#[track_caller]
fn assert_applied(
    store: &MemoryAttemptLimiter<ManualClock>,
    receipt: MemoryAttemptReceipt,
    outcome: AttemptOutcome,
    failures: u32,
) -> Duration {
    let AttemptCompletionResult::Applied(done) = store.complete(receipt, outcome).unwrap() else {
        panic!("expected {outcome:?} to apply")
    };
    assert_eq!(done.outcome(), outcome);
    assert_eq!(done.consecutive_failures(), failures);
    done.retry_after().duration()
}

#[test]
fn failure_delays_escalate_cap_and_success_resets() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 2);
    let policy = policy();
    let subject = user(&policy);
    for (expected, delay) in [(1, 10), (2, 20), (3, 40), (4, 40)] {
        let admission = admit(&store, subject);
        assert_busy(&store, subject);
        let retry = assert_applied(&store, admission, AttemptOutcome::Failure, expected);
        assert_eq!(retry, ms(delay));
        assert!(matches!(
            store.admit(subject).unwrap(),
            AttemptAdmission::Denied(AttemptDenial::Backoff { .. })
        ));
        clock.advance(ms(delay));
    }
    let success = admit(&store, subject);
    assert_applied(&store, success, AttemptOutcome::Success, 0);
    let next = admit(&store, subject);
    assert_applied(&store, next, AttemptOutcome::Failure, 1);
}

#[test]
fn stale_receipts_cannot_reset_new_failure_state_or_other_stores() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 1);
    let other = with_clock(&clock, 1);
    let policy = policy();
    let subject = user(&policy);
    let old = admit(&store, subject);
    clock.set(ms(20));
    assert!(matches!(
        store.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Backoff { .. })
    ));
    clock.set(ms(30));
    let current = admit(&store, subject);
    assert_eq!(
        store.complete(old, AttemptOutcome::Success).unwrap(),
        AttemptCompletionResult::Stale
    );
    assert_eq!(
        other.complete(current, AttemptOutcome::Success).unwrap(),
        AttemptCompletionResult::Stale
    );
    assert_busy(&store, subject);
}

#[test]
fn a_receipt_that_outlives_its_removed_subject_cannot_complete_a_later_lease() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 1);
    let policy = policy();
    let subject = user(&policy);
    let first = admit(&store, subject);
    clock.set(ms(120));
    let second = admit(&store, subject);
    assert_applied(&store, second, AttemptOutcome::Success, 0);
    let third = admit(&store, subject);
    assert_eq!(
        store.complete(first, AttemptOutcome::Success).unwrap(),
        AttemptCompletionResult::Stale
    );
    assert_busy(&store, subject);
    assert_applied(&store, third, AttemptOutcome::Failure, 1);
}

#[test]
fn a_lease_deadline_past_representable_time_is_refused_and_a_held_lease_still_expires() {
    let end = Duration::MAX;
    let clock = ManualClock::at(end.saturating_sub(ms(20)));
    let store = with_clock(&clock, 1);
    let policy = policy();
    let subject = user(&policy);
    let first = admit(&store, subject);
    clock.set(end.saturating_sub(ms(1)));
    assert!(matches!(
        store.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { retry_after })
            if retry_after.duration() == ms(1)
    ));
    clock.set(end);
    for _ in 0..2 {
        assert!(matches!(
            store.admit(subject),
            Err(MemoryAttemptError::ClockExhausted)
        ));
    }
    assert_eq!(
        store.complete(first, AttemptOutcome::Success).unwrap(),
        AttemptCompletionResult::Stale
    );
}

#[test]
fn bounded_storage_reclaims_quiet_subjects_and_never_evicts_live_lease() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 1);
    let policy = policy();
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let first = hasher.hash_attempt_for(&policy, b"first");
    let second = hasher.hash_attempt_for(&policy, b"second");
    drop(admit(&store, first));
    for millis in [19, 119] {
        clock.set(ms(millis));
        assert!(matches!(
            store.admit(second).unwrap(),
            AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
        ));
    }
    clock.set(ms(120));
    for _ in 0..2 {
        if matches!(store.admit(second).unwrap(), AttemptAdmission::Admitted(_)) {
            return;
        }
    }
    panic!("expired subject not reclaimed");
}

#[test]
fn quiet_period_resets_failures_and_abandonment_counts() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 1);
    let policy = policy();
    let subject = user(&policy);
    let first = admit(&store, subject);
    assert_applied(&store, first, AttemptOutcome::Abandoned, 1);
    clock.set(ms(100));
    let next = admit(&store, subject);
    assert_applied(&store, next, AttemptOutcome::Failure, 1);
}

#[test]
fn policy_validates_relations_fingerprints_all_parameters_and_bounds_overflow() {
    let original = policy();
    assert_eq!(original.delay(u32::MAX), ms(40));
    assert_eq!(
        build_policy([40, 10, 100, 20]),
        Err(AttemptPolicyError::MaximumBelowInitial)
    );
    assert_eq!(
        build_policy([10, 40, 20, 20]),
        Err(AttemptPolicyError::QuietBelowMaximum)
    );
    for values in [
        [11, 40, 100, 20],
        [10, 41, 100, 20],
        [10, 40, 101, 20],
        [10, 40, 100, 21],
    ] {
        assert_ne!(
            original.fingerprint(),
            build_policy(values).unwrap().fingerprint()
        );
    }
}

#[test]
fn backwards_clock_does_not_shorten_delay_or_clear_active_lease() {
    let clock = ManualClock::default();
    clock.set(ms(100));
    let store = with_clock(&clock, 1);
    let policy = policy();
    let subject = user(&policy);
    let r = admit(&store, subject);
    assert_applied(&store, r, AttemptOutcome::Failure, 1);
    clock.set(ms(1));
    assert!(matches!(
        store.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Backoff { retry_after }) if retry_after.duration() == ms(10)
    ));
    clock.set(ms(110));
    let current = admit(&store, subject);
    clock.set(ms(0));
    assert!(matches!(
        store.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { retry_after }) if retry_after.duration() == ms(20)
    ));
    assert_applied(&store, current, AttemptOutcome::Success, 0);
}

#[test]
fn quiet_expiry_never_evicts_a_longer_active_lease() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 1);
    let policy = build_policy([10, 40, 100, 1000]).unwrap();
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let first = hasher.hash_attempt_for(&policy, b"first");
    let r = admit(&store, first);
    clock.set(ms(500));
    assert_busy(&store, first);
    assert!(matches!(
        store
            .admit(hasher.hash_attempt_for(&policy, b"other"))
            .unwrap(),
        AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
    ));
    assert_applied(&store, r, AttemptOutcome::Success, 0);
}

#[test]
fn completion_error_can_only_report_poisoned_state() {
    use runlimit_memory::attempts::MemoryAttemptCompletionError;
    use std::sync::atomic::AtomicBool;
    #[derive(Clone)]
    struct PanickingClock(Arc<AtomicBool>);
    impl Clock for PanickingClock {
        fn now(&self) -> Duration {
            assert!(!self.0.load(Ordering::SeqCst), "injected clock panic");
            Duration::ZERO
        }
    }
    let panic_clock = Arc::new(AtomicBool::new(false));
    let store = MemoryAttemptLimiter::builder(NonZeroUsize::new(1).unwrap())
        .with_clock(PanickingClock(panic_clock.clone()))
        .build();
    let policy = policy();
    let subject = user(&policy);
    let r = admit(&store, subject);
    panic_clock.store(true, Ordering::SeqCst);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.admit(subject))).is_err()
    );
    let MemoryAttemptCompletionError = store.complete(r, AttemptOutcome::Success).unwrap_err();
}

#[test]
fn cleanup_examines_sixteen_keys_per_admission_then_resumes_and_wraps() {
    let clock = ManualClock::default();
    let store = with_clock(&clock, 20);
    let policy = build_policy([10, 40, 1000, 2000]).unwrap();
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let mut subjects: Vec<_> = (0..20u8)
        .map(|index| hasher.hash_attempt_for(&policy, [index]))
        .collect();
    subjects.sort_by_key(|subject| subject.into_unbound_subject_key().into_bytes());
    let (live, failed) = subjects.split_at(16);
    let held: Vec<_> = live.iter().map(|subject| admit(&store, *subject)).collect();
    for subject in failed {
        let reservation = admit(&store, *subject);
        assert_applied(&store, reservation, AttemptOutcome::Failure, 1);
    }
    for _ in 0..2 {
        assert_busy(&store, live[15]);
    }
    clock.set(ms(1000));
    let newcomer = hasher.hash_attempt_for(&policy, b"newcomer");
    assert!(matches!(
        store.admit(newcomer).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
    ));
    let admitted = admit(&store, newcomer);
    assert_busy(&store, live[0]);
    drop(admitted);
    drop(held);
}
