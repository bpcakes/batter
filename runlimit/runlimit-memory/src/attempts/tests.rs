use super::{AttemptState, MemoryAttemptError, MemoryAttemptLimiter};
use crate::test_support::{
    ManualClock,
    attempts::{admit, assert_busy, ms, policy, user, with_clock},
};
use runlimit_core::{
    KeyHasher,
    attempts::{
        AttemptAdmission, AttemptCompletionResult, AttemptDenial, AttemptObservation,
        AttemptObserver, AttemptOutcome, FailedAttempts,
    },
};
use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Recorder(Mutex<Vec<AttemptObservation>>);

impl AttemptObserver for Recorder {
    fn observe(&self, observation: AttemptObservation) {
        self.0.lock().unwrap().push(observation);
    }
}

#[test]
fn a_refused_lease_deadline_still_stores_the_settled_subject() {
    let policy = policy();
    let end = Duration::MAX;
    let clock = ManualClock::at(end.saturating_sub(ms(150)));
    let limiter = with_clock(&clock, 1);
    let subject = user(&policy);
    let _abandoned = admit(&limiter, subject);
    assert_busy(&limiter, subject);
    clock.set(end.saturating_sub(ms(10)));
    assert!(matches!(
        limiter.admit(subject),
        Err(MemoryAttemptError::ClockExhausted)
    ));
    assert!(limiter.state.lock().unwrap().entries.is_empty());
}

#[test]
fn an_exhausted_receipt_sequence_still_stores_the_settled_subject() {
    let policy = policy();
    let clock = ManualClock::default();
    let limiter = with_clock(&clock, 1);
    let subject = user(&policy);
    let _abandoned = admit(&limiter, subject);
    assert_busy(&limiter, subject);
    limiter.state.lock().unwrap().generation = u64::MAX;
    clock.set(ms(120));
    assert!(matches!(
        limiter.admit(subject),
        Err(MemoryAttemptError::SequenceExhausted)
    ));
    assert!(limiter.state.lock().unwrap().entries.is_empty());
}

#[test]
fn cleanup_stores_the_failure_of_an_expired_lease_it_retains() {
    let policy = policy();
    let clock = ManualClock::default();
    let limiter = with_clock(&clock, 2);
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let _abandoned = admit(&limiter, hasher.hash_attempt_for(&policy, b"first"));
    clock.set(ms(25));
    let _held = admit(&limiter, hasher.hash_attempt_for(&policy, b"second"));
    let state = limiter.state.lock().unwrap();
    let expired = AttemptState::Failed(FailedAttempts::new(NonZeroU32::MIN, ms(20), ms(30)));
    let mut states: Vec<_> = state.entries.values().map(|entry| entry.state).collect();
    states.retain(|state| !matches!(state, AttemptState::Leased(_)));
    assert_eq!(state.entries.len(), 2);
    assert_eq!(states, [expired]);
}

#[test]
fn completing_an_expired_receipt_counts_the_expiry_without_waiting_for_an_admission() {
    let policy = policy();
    let clock = ManualClock::default();
    let recorder = Arc::new(Recorder::default());
    let limiter = with_clock(&clock, 1).with_observer(recorder.clone());
    let subject = user(&policy);
    let stored = |limiter: &MemoryAttemptLimiter<ManualClock>| {
        let state = limiter.state.lock().unwrap();
        assert!(state.entries.len() <= 1);
        state.entries.values().next().map(|entry| entry.state)
    };

    let expired = admit(&limiter, subject);
    clock.set(ms(25));
    assert_eq!(
        limiter.complete(expired, AttemptOutcome::Success).unwrap(),
        AttemptCompletionResult::Stale
    );
    assert_eq!(
        stored(&limiter),
        Some(AttemptState::Failed(FailedAttempts::new(
            NonZeroU32::MIN,
            ms(20),
            ms(30)
        )))
    );
    let backoff = AttemptDenial::Backoff {
        retry_after: runlimit_core::Delay::new(ms(5)),
    };
    assert!(matches!(
        limiter.admit(subject).unwrap(),
        AttemptAdmission::Denied(denial) if denial == backoff
    ));

    clock.set(ms(30));
    let quiet = admit(&limiter, subject);
    clock.set(ms(150));
    assert_eq!(
        limiter.complete(quiet, AttemptOutcome::Failure).unwrap(),
        AttemptCompletionResult::Stale
    );
    assert_eq!(stored(&limiter), None);
    assert_eq!(
        *recorder.0.lock().unwrap(),
        [
            AttemptObservation::Admitted,
            AttemptObservation::Stale,
            AttemptObservation::Denied(backoff),
            AttemptObservation::Admitted,
            AttemptObservation::Stale,
        ]
    );
}
