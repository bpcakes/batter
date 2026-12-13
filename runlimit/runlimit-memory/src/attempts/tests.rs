use super::{AttemptState, MemoryAttemptError, MemoryAttemptLimiter};
use crate::test_support::ManualClock;
use runlimit_core::{
    KeyHasher, PolicyId, QuotaPeriod, ScopeId,
    attempts::{
        AttemptAdmission, AttemptCompletionResult, AttemptDenial, AttemptObservation,
        AttemptObserver, AttemptOutcome, AttemptPolicy, FailedAttempts,
    },
};
use std::{
    num::{NonZeroU32, NonZeroUsize},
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

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn policy() -> AttemptPolicy {
    let period = |value| QuotaPeriod::new(ms(value)).unwrap();
    AttemptPolicy::new(
        PolicyId::new("auth").unwrap(),
        ScopeId::new("identifier").unwrap(),
        period(10),
        period(40),
        period(100),
        period(20),
    )
    .unwrap()
}

#[test]
fn a_refused_lease_deadline_still_stores_the_settled_subject() {
    let policy = policy();
    let end = Duration::MAX;
    let clock = ManualClock::at(end.saturating_sub(ms(150)));
    let limiter = MemoryAttemptLimiter::builder(NonZeroUsize::MIN)
        .with_clock(clock.clone())
        .build();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let AttemptAdmission::Admitted(_abandoned) = limiter.admit(subject).unwrap() else {
        panic!("first admission was denied");
    };
    assert!(matches!(
        limiter.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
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
    let limiter = MemoryAttemptLimiter::builder(NonZeroUsize::MIN)
        .with_clock(clock.clone())
        .build();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let AttemptAdmission::Admitted(_abandoned) = limiter.admit(subject).unwrap() else {
        panic!("first admission was denied");
    };
    assert!(matches!(
        limiter.admit(subject).unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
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
    let limiter = MemoryAttemptLimiter::builder(NonZeroUsize::new(2).unwrap())
        .with_clock(clock.clone())
        .build();
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let AttemptAdmission::Admitted(_abandoned) = limiter
        .admit(hasher.hash_attempt_for(&policy, b"first"))
        .unwrap()
    else {
        panic!("first admission was denied");
    };
    clock.set(ms(25));
    let AttemptAdmission::Admitted(_held) = limiter
        .admit(hasher.hash_attempt_for(&policy, b"second"))
        .unwrap()
    else {
        panic!("second admission was denied");
    };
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
    let limiter = MemoryAttemptLimiter::builder(NonZeroUsize::MIN)
        .with_clock(clock.clone())
        .build()
        .with_observer(recorder.clone());
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let stored = |limiter: &MemoryAttemptLimiter<ManualClock>| {
        let state = limiter.state.lock().unwrap();
        assert!(state.entries.len() <= 1);
        state.entries.values().next().map(|entry| entry.state)
    };

    let AttemptAdmission::Admitted(expired) = limiter.admit(subject).unwrap() else {
        panic!("first admission was denied");
    };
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
    let AttemptAdmission::Admitted(quiet) = limiter.admit(subject).unwrap() else {
        panic!("admission after the delay was denied");
    };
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
