use runlimit_core::{Allowance, BatchDecision, Check, Decision, QuotaDenial};

use crate::{
    Clock, MemoryBatchError, MemoryStoreConfig, MemoryStoreStats, PoisonedShardError, SystemClock,
    shards::{BatchSessionError, CheckSessionError, remaining_duration},
    shell::{ShellBuilder, StoreAlgorithm, StoreShell},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Entry {
    used: u64,
}

impl Entry {
    pub(crate) fn evaluate(
        self,
        check: &Check<'_>,
        expires: u128,
        now: u128,
    ) -> Result<(Self, Allowance), QuotaDenial> {
        let limit = check.policy().limit();
        let replenishes_after = remaining_duration(expires - now);
        self.used
            .checked_add(check.cost())
            .and_then(|used| {
                let allowance = Allowance::from_usage(limit, used, replenishes_after).ok()?;
                Some((Self { used }, allowance))
            })
            .ok_or_else(|| QuotaDenial::new(limit, replenishes_after))
    }

    pub(crate) fn denial(self, check: &Check<'_>, expires: u128, now: u128) -> Option<QuotaDenial> {
        self.evaluate(check, expires, now).err()
    }

    pub(crate) fn charge(self, check: &Check<'_>, expires: u128, now: u128) -> (Self, Allowance) {
        self.evaluate(check, expires, now)
            .expect("a preflighted check is admitted at commit under the same locks and clock")
    }

    pub(crate) fn open(check: &Check<'_>, now: u128) -> (Self, Allowance, u128) {
        let window = check.policy().window();
        let allowance =
            Allowance::from_usage(check.policy().limit(), check.cost(), window.duration())
                .expect("a check's cost never exceeds its policy's capacity");
        let entry = Self { used: check.cost() };
        (entry, allowance, now + u128::from(window.millis()))
    }
}

mod fixed_window {
    use std::convert::Infallible;

    use runlimit_core::{Allowance, Check, CounterKey, FixedWindowPolicy};

    use super::Entry;
    use crate::shards::{EntryWrite, PendingToken, QuotaAlgorithm, QuotaEvaluation, Shard};

    pub(crate) struct FixedWindowAlgorithm;

    pub(crate) struct PendingConsumption {
        counter_key: CounterKey,
        allowance: Allowance,
        write: EntryWrite<Entry>,
    }

    impl PendingToken for PendingConsumption {
        type Entry = Entry;

        fn into_write(self) -> EntryWrite<Entry> {
            self.write
        }
        fn counter_key(&self) -> CounterKey {
            self.counter_key
        }

        fn allowance(&self) -> Allowance {
            self.allowance
        }
    }

    impl QuotaAlgorithm for FixedWindowAlgorithm {
        type Policy = FixedWindowPolicy;
        type Entry = Entry;
        type Token = PendingConsumption;
        type EvalError = Infallible;

        fn evaluate(
            shard: &Shard<Self::Entry>,
            check: &Check<'_, Self::Policy>,
            now_millis: u128,
        ) -> Result<QuotaEvaluation<Self::Token>, Self::EvalError> {
            let counter_key = check.counter_key();
            if let Some((active, expires)) = shard.active_entry(counter_key, now_millis) {
                let (entry, allowance) = match active.evaluate(check, expires, now_millis) {
                    Ok(charged) => charged,
                    Err(denial) => return Ok(QuotaEvaluation::Denied(denial)),
                };
                return Ok(QuotaEvaluation::Allowed(PendingConsumption {
                    counter_key,
                    allowance,
                    write: EntryWrite::UpdateActive(entry),
                }));
            }

            let (entry, allowance, expires_at_millis) = Entry::open(check, now_millis);
            Ok(QuotaEvaluation::Allowed(PendingConsumption {
                counter_key,
                allowance,
                write: EntryWrite::Replace {
                    entry,
                    expires_at_millis,
                },
            }))
        }
    }
}

pub(crate) use fixed_window::FixedWindowAlgorithm;

impl StoreAlgorithm for FixedWindowAlgorithm {
    type CheckError = PoisonedShardError;
    type CheckAllError = MemoryBatchError;

    fn check_error(error: CheckSessionError<Self::EvalError>) -> PoisonedShardError {
        match error {
            CheckSessionError::PoisonedShard(poisoned) => poisoned,
            CheckSessionError::Evaluation(never) => match never {},
        }
    }

    fn check_all_error(error: BatchSessionError<Self::EvalError>) -> MemoryBatchError {
        match error {
            BatchSessionError::Store(store) => store,
            BatchSessionError::Evaluation(never) => match never {},
        }
    }
}

/// A sharded, hard-bounded, process-local fixed-window store.
///
/// The store never evicts an active key to admit a new one. Every check touches
/// only the shards required by that check and performs a bounded amount of
/// expiry cleanup. An atomic batch locks its shards in deterministic order.
///
/// If application code panics while a shard is locked, that shard remains
/// poisoned and every later operation touching it fails closed with
/// [`PoisonedShardError`]. [`MemoryStore::recover_poisoned`] is an explicit
/// availability tradeoff: it restores poisoned shards by discarding their
/// counters rather than trusting state whose consistency is unknown.
pub struct MemoryStore<C = SystemClock> {
    shell: StoreShell<FixedWindowAlgorithm, C>,
}

/// Builds an empty [`MemoryStore`] with its clock chosen before any quota
/// state exists.
///
/// Clock readings are coordinates for every timestamp stored in the shards,
/// so the clock is part of the store's identity rather than mutable runtime
/// configuration. A built store therefore exposes no clock-replacement API.
///
/// ```compile_fail,E0599
/// use std::time::Duration;
/// use runlimit_memory::{Clock, MemoryStore, MemoryStoreConfig};
///
/// struct TestClock;
/// impl Clock for TestClock {
///     fn now(&self) -> Duration { Duration::ZERO }
/// }
///
/// let store = MemoryStore::new(MemoryStoreConfig::new(1)?);
/// let store = store.with_clock(TestClock);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub struct MemoryStoreBuilder<C = SystemClock> {
    shell: ShellBuilder<C>,
}

crate::shell::impl_store!(
    MemoryStore,
    MemoryStoreBuilder,
    runlimit_core::FixedWindowPolicy,
    PoisonedShardError,
    MemoryBatchError
);

impl<C: Clock> MemoryStore<C> {
    /// Evaluates and, when allowed, consumes one check.
    ///
    /// # Errors
    ///
    /// Returns an error without allowing the request when the target shard is
    /// poisoned.
    pub fn check(&self, check: &Check<'_>) -> Result<Decision, PoisonedShardError> {
        self.shell.check(check)
    }

    /// Evaluates a nonempty batch atomically.
    ///
    /// If any check is denied, none of the checks consumes quota. Returned
    /// allowed decisions preserve input order.
    ///
    /// # Errors
    ///
    /// Returns an error before quota consumption when the batch is empty,
    /// exceeds its configured bound, mixes quota modes, contains a duplicate
    /// key, targets more distinct keys at one shard than that shard can ever
    /// store, or a touched shard is poisoned.
    pub fn check_all(&self, checks: &[Check<'_>]) -> Result<BatchDecision, MemoryBatchError> {
        self.shell.check_all(checks)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use runlimit_core::{
        AdmissionOutcome, BatchDecision, BatchDecisionView, BatchError, Check, CleanupOutcome,
        ConsumptionStatus, Decision, Delay, Denial, KeyHasher, MAX_LIMIT, MAX_WINDOW,
        MAX_WINDOW_MILLIS, Observation, Observer, QuotaMode, SubjectKey,
    };

    use super::{Entry, MemoryBatchError, MemoryStore};
    use crate::test_support::{
        ManualClock, RecordedObservation, RecordedOperation, RecordingObserver, allowance,
        assert_shadow_capacity, assert_shadow_rollback, fixed_window as policy, quota, subject,
    };
    use crate::{Clock, MemoryStoreConfig, shards::counter_key_hash};

    fn single_decision(batch: &BatchDecision) -> Decision {
        match batch.view() {
            BatchDecisionView::Allowed {
                allowances: [allowance],
            } => Decision::allowed(*allowance),
            BatchDecisionView::Denied {
                index: 0,
                batch_size,
                denial,
            } if batch_size.get() == 1 => Decision::denied(denial),
            BatchDecisionView::ShadowDenied {
                index: 0,
                batch_size,
                denial,
            } if batch_size.get() == 1 => Decision::shadow_denied(denial),
            other => panic!("a one-check batch yields exactly one decision: {other:?}"),
        }
    }

    fn storage_capacity(retry_after: Option<Duration>) -> Denial {
        Denial::StorageCapacity {
            retry_after: retry_after.map(Delay::new),
        }
    }

    fn with_clock<C: Clock>(config: MemoryStoreConfig, clock: C) -> MemoryStore<C> {
        MemoryStore::builder(config).with_clock(clock).build()
    }

    struct PanickingObserver;

    impl Observer for PanickingObserver {
        fn observe(&self, _observation: &Observation<'_>) {
            panic!("observer failure");
        }
    }

    #[test]
    fn hmac_subjects_are_evenly_and_deterministically_sharded() {
        const SHARD_COUNT: usize = 16;
        const SUBJECT_COUNT: u64 = 4_096;

        let config = MemoryStoreConfig::new(SHARD_COUNT)
            .unwrap()
            .with_shard_count(SHARD_COUNT)
            .unwrap();
        let first = with_clock(config.clone(), ManualClock::default());
        let second = with_clock(config, ManualClock::default());
        let policy = policy("auth.login", "client", 2, Duration::from_mins(1));
        let key_hasher = KeyHasher::new([0x42; 32]).unwrap();
        let mut counts = [0_usize; SHARD_COUNT];

        for value in 0_u64..SUBJECT_COUNT {
            let subject = key_hasher.hash_for(&policy, value.to_le_bytes());
            let key = Check::new(subject).counter_key();
            let first_index = first.shell.shards().shard_index(&key);

            assert_eq!(first_index, second.shell.shards().shard_index(&key));
            counts[first_index] += 1;
        }

        assert!(
            counts.iter().all(|&count| (176..=336).contains(&count)),
            "uniform HMAC output should spread across every shard: {counts:?}"
        );
    }

    #[test]
    fn the_entries_map_distinguishes_deliberate_prehash_collisions() {
        let first_policy = policy("auth.login", "client", 1, Duration::from_mins(1));
        let second_policy = policy("auth.reset", "client", 2, Duration::from_mins(1));
        let first_subject = SubjectKey::from_digest([0_u8; 32]);
        let first_key = Check::new(first_subject.bind(&first_policy)).counter_key();

        let zero_second_key =
            Check::new(SubjectKey::from_digest([0_u8; 32]).bind(&second_policy)).counter_key();
        let colliding_subject_word =
            counter_key_hash(first_key) ^ counter_key_hash(zero_second_key);
        let mut second_digest = [0_u8; 32];
        second_digest[..8].copy_from_slice(&colliding_subject_word.to_le_bytes());
        let second_subject = SubjectKey::from_digest(second_digest);
        let second_key = Check::new(second_subject.bind(&second_policy)).counter_key();

        assert_ne!(first_key, second_key);
        assert_eq!(counter_key_hash(first_key), counter_key_hash(second_key));

        let store = with_clock(MemoryStoreConfig::new(4).unwrap(), ManualClock::default());
        let first_check = Check::new(first_subject.bind(&first_policy));
        let second_check = Check::new(second_subject.bind(&second_policy));

        assert!(store.check(&first_check).unwrap().permits_request());
        assert!(store.check(&second_check).unwrap().permits_request());
        assert_eq!(store.stats().unwrap().entries(), 2);
        assert!(!store.check(&first_check).unwrap().permits_request());
        assert!(store.check(&second_check).unwrap().permits_request());
    }

    #[test]
    fn corrupt_quota_state_fails_closed() {
        let policy = policy("auth.login", "client", 3, Duration::from_secs(60));
        let check = Check::new(subject(1).bind(&policy));
        let key = check.counter_key();
        for used in [4, u64::MAX] {
            let store = with_clock(MemoryStoreConfig::new(2).unwrap(), ManualClock::default());
            {
                let mut shard = store.shell.shards().shard(0).lock().unwrap();
                assert!(shard.replace(key, Entry { used }, 60_000).is_none());
            }

            let prefix = Check::new(subject(2).bind(&policy));
            let result = store.check_all(&[prefix, check]).unwrap();
            assert!(matches!(
                result.view(),
                BatchDecisionView::Denied {
                    index: 1,
                    denial: Denial::QuotaExceeded(_),
                    ..
                }
            ));
            assert_eq!(store.stats().unwrap().entries(), 1);
            assert!(
                store
                    .check(&prefix.with_cost(3).unwrap())
                    .unwrap()
                    .permits_request()
            );
            assert_eq!(
                store.check(&check),
                Ok(Decision::denied(quota(3, Duration::from_secs(60))))
            );
        }
    }

    #[test]
    fn debug_output_is_useful_without_exposing_counter_state() {
        let store = with_clock(MemoryStoreConfig::new(8).unwrap(), ManualClock::default());
        let policy = policy("auth.login", "client", 2, Duration::from_mins(1));
        store
            .check(&Check::new(subject(0xab).bind(&policy)))
            .expect("store is available");

        let output = format!("{store:?}");

        assert!(output.starts_with("MemoryStore { config: MemoryStoreConfig"));
        assert!(output.contains("max_keys: 8"));
        assert!(output.contains("poisoned_shards: 0"));
        assert!(output.contains("shard_state: [REDACTED]"));
        assert!(!output.contains("CounterKey"));
        assert!(!output.contains("expires_at_millis"));
        assert!(!output.contains("used:"));
    }

    #[test]
    fn enforces_quota_and_reports_exact_retry_duration() {
        let clock = ManualClock::default();
        let store = with_clock(MemoryStoreConfig::new(8).unwrap(), clock.clone());
        let policy = policy("auth.login", "client", 2, Duration::from_mins(1));
        let check = Check::new(subject(1).bind(&policy));

        let first = store.check(&check).unwrap();
        assert_eq!(
            first,
            Decision::allowed(allowance(2, 1, Duration::from_mins(1)))
        );

        let second = store.check(&check).unwrap();
        assert_eq!(
            second,
            Decision::allowed(allowance(2, 0, Duration::from_mins(1)))
        );

        let denied = store.check(&check).unwrap();
        assert!(!denied.permits_request());
        assert_eq!(denied, Decision::denied(quota(2, Duration::from_mins(1))));

        clock.advance(Duration::from_secs(10));
        assert_eq!(
            store.check(&check).unwrap(),
            Decision::denied(quota(2, Duration::from_secs(50)))
        );

        clock.advance(Duration::from_secs(50));
        let reset = store.check(&check).unwrap();
        assert_eq!(
            reset,
            Decision::allowed(allowance(2, 1, Duration::from_mins(1)))
        );
    }

    #[test]
    fn shadow_mode_reports_quota_without_consuming_or_rejecting() {
        let clock = ManualClock::default();
        let store = with_clock(MemoryStoreConfig::new(4).unwrap(), clock.clone());
        let enforced = policy("auth.login", "client", 1, Duration::from_mins(1));
        let shadow = enforced.clone().with_quota_mode(QuotaMode::Shadow);
        let subject = subject(7);

        assert!(
            store
                .check(&Check::new(subject.bind(&shadow)))
                .unwrap()
                .permits_request()
        );
        let shadow_denial = store.check(&Check::new(subject.bind(&shadow))).unwrap();
        assert!(shadow_denial.permits_request());
        assert_eq!(
            shadow_denial,
            Decision::shadow_denied(quota(1, Duration::from_mins(1)))
        );

        let enforced_denial = store.check(&Check::new(subject.bind(&enforced))).unwrap();
        assert!(!enforced_denial.permits_request());
        assert_eq!(
            enforced_denial,
            Decision::denied(quota(1, Duration::from_mins(1)))
        );

        clock.advance(Duration::from_mins(1));
        assert!(
            store
                .check(&Check::new(subject.bind(&enforced)))
                .unwrap()
                .permits_request()
        );
    }

    #[test]
    fn shadow_batches_roll_back_and_capacity_denials_remain_enforced() {
        let store = with_clock(MemoryStoreConfig::new(3).unwrap(), ManualClock::default());
        let shadow = policy("auth.login", "client", 1, Duration::from_mins(1))
            .with_quota_mode(QuotaMode::Shadow);
        assert_shadow_rollback(
            &shadow,
            |check| store.check(check).unwrap(),
            |checks| store.check_all(checks).unwrap(),
        );
        let full = with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default());
        assert_shadow_capacity(&shadow, |check| full.check(check).unwrap());
    }

    #[test]
    fn mixed_shadow_and_enforced_batches_fail_before_consumption() {
        let store = with_clock(MemoryStoreConfig::new(4).unwrap(), ManualClock::default());
        let enforced = policy("auth.login", "client", 1, Duration::from_mins(1));
        let shadow = policy("auth.reset", "client", 1, Duration::from_mins(1))
            .with_quota_mode(QuotaMode::Shadow);
        let result = store.check_all(&[
            Check::new(subject(1).bind(&enforced)),
            Check::new(subject(2).bind(&shadow)),
        ]);

        assert!(matches!(
            result,
            Err(MemoryBatchError::InvalidBatch(
                BatchError::MixedQuotaModes { index: 1, .. }
            ))
        ));
        assert_eq!(store.stats().unwrap().entries(), 0);
    }

    #[test]
    fn observer_reports_outcomes_cleanup_and_capacity_headroom() {
        let observer = Arc::new(RecordingObserver::default());
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default())
            .with_observer(observer.clone());
        let limited = policy("auth.login", "client", 1, Duration::from_mins(1));

        assert!(
            store
                .check(&Check::new(subject(1).bind(&limited)))
                .unwrap()
                .permits_request()
        );
        assert!(
            !store
                .check(&Check::new(subject(1).bind(&limited)))
                .unwrap()
                .permits_request()
        );
        assert!(
            !store
                .check(&Check::new(subject(2).bind(&limited)))
                .unwrap()
                .permits_request()
        );

        let observations = observer.take();
        assert_eq!(observations.len(), 9);
        for (outcome, consumption) in [
            (AdmissionOutcome::Allowed, ConsumptionStatus::Consumed),
            (
                AdmissionOutcome::QuotaDenied,
                ConsumptionStatus::NotConsumed,
            ),
            (
                AdmissionOutcome::CapacityDenied,
                ConsumptionStatus::NotConsumed,
            ),
        ] {
            assert!(observations.contains(&RecordedObservation::Admission {
                operation: RecordedOperation::Check,
                outcome,
                consumption,
            }));
        }
        assert_eq!(
            observations
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        RecordedObservation::Cleanup(8, CleanupOutcome::Confirmed { removed: 0 })
                    )
                })
                .count(),
            3
        );
        assert_eq!(
            observations
                .iter()
                .filter(|event| matches!(event, RecordedObservation::Capacity(c)
                if (c.used(), c.capacity(), c.headroom()) == (1, 1, 0)))
                .count(),
            3
        );
    }

    #[test]
    fn observers_run_after_unlock_and_panics_are_isolated() {
        let observer = Arc::new(RecordingObserver::default());
        let store = Arc::new(
            with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default())
                .with_observer(observer.clone()),
        );
        observer.read_stats_on_observe(&store, MemoryStore::stats);
        let limited = policy("auth.login", "client", 1, Duration::from_mins(1));
        let check = Check::new(subject(1).bind(&limited));

        assert!(store.check(&check).unwrap().permits_request());
        assert_eq!(observer.take().len(), 3);

        let panicking_store =
            with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default())
                .with_observer(Arc::new(PanickingObserver));
        assert!(panicking_store.check(&check).unwrap().permits_request());
        assert!(!panicking_store.check(&check).unwrap().permits_request());
    }

    #[test]
    fn single_check_matches_a_one_element_batch_across_state_transitions() {
        #[derive(Clone, Copy)]
        struct Step {
            now: Duration,
            subject: u8,
            cost: u64,
            expected: Decision,
        }

        let config = MemoryStoreConfig::new(2)
            .unwrap()
            .with_shard_count(1)
            .unwrap()
            .with_max_expired_removals_per_check(1)
            .unwrap();
        let single_clock = ManualClock::default();
        let batch_clock = ManualClock::default();
        let single_store = with_clock(config.clone(), single_clock.clone());
        let batch_store = with_clock(config, batch_clock.clone());
        let policy = policy("auth.login", "client", 5, Duration::from_millis(10));
        let steps = [
            Step {
                now: Duration::ZERO,
                subject: 1,
                cost: 2,
                expected: Decision::allowed(allowance(5, 3, Duration::from_millis(10))),
            },
            Step {
                now: Duration::from_millis(3),
                subject: 1,
                cost: 2,
                expected: Decision::allowed(allowance(5, 1, Duration::from_millis(7))),
            },
            Step {
                now: Duration::from_millis(3),
                subject: 1,
                cost: 2,
                expected: Decision::denied(quota(5, Duration::from_millis(7))),
            },
            Step {
                now: Duration::from_millis(9),
                subject: 1,
                cost: 1,
                expected: Decision::allowed(allowance(5, 0, Duration::from_millis(1))),
            },
            Step {
                now: Duration::from_millis(10),
                subject: 1,
                cost: 3,
                expected: Decision::allowed(allowance(5, 2, Duration::from_millis(10))),
            },
            Step {
                now: Duration::from_millis(8),
                subject: 1,
                cost: 1,
                expected: Decision::allowed(allowance(5, 1, Duration::from_millis(10))),
            },
            Step {
                now: Duration::from_millis(10),
                subject: 2,
                cost: 1,
                expected: Decision::allowed(allowance(5, 4, Duration::from_millis(10))),
            },
            Step {
                now: Duration::from_millis(10),
                subject: 3,
                cost: 1,
                expected: Decision::denied(storage_capacity(Some(Duration::from_millis(10)))),
            },
            Step {
                now: Duration::from_millis(20),
                subject: 3,
                cost: 1,
                expected: Decision::allowed(allowance(5, 4, Duration::from_millis(10))),
            },
        ];

        for (index, step) in steps.into_iter().enumerate() {
            single_clock.set(step.now);
            batch_clock.set(step.now);
            let check = Check::new(subject(step.subject).bind(&policy))
                .with_cost(step.cost)
                .unwrap();

            let single = single_store.check(&check).unwrap();
            let batch =
                single_decision(&batch_store.check_all(std::slice::from_ref(&check)).unwrap());

            assert_eq!(single, batch, "step {index}");
            assert_eq!(single, step.expected, "step {index}");
        }

        assert_eq!(single_store.stats().unwrap(), batch_store.stats().unwrap());
    }

    #[test]
    fn windows_remain_exact_across_the_u64_millisecond_boundary() {
        let clock = ManualClock::at(Duration::from_millis(u64::MAX));
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), clock.clone());
        let policy = policy("auth.login", "client", MAX_LIMIT, MAX_WINDOW);
        let check = Check::new(subject(1).bind(&policy))
            .with_cost(MAX_LIMIT)
            .unwrap();

        let first = store.check(&check).unwrap();
        assert_eq!(
            first,
            Decision::allowed(allowance(MAX_LIMIT, 0, MAX_WINDOW))
        );

        let denied = store.check(&check).unwrap();
        assert_eq!(denied, Decision::denied(quota(MAX_LIMIT, MAX_WINDOW)));

        clock.advance(Duration::from_millis(MAX_WINDOW_MILLIS - 1));
        let nearly_reset = store.check(&check).unwrap();
        assert_eq!(
            nearly_reset,
            Decision::denied(quota(MAX_LIMIT, Duration::from_millis(1)))
        );

        clock.advance(Duration::from_millis(1));
        let reset = store.check(&check).unwrap();
        assert_eq!(
            reset,
            Decision::allowed(allowance(MAX_LIMIT, 0, MAX_WINDOW))
        );
    }

    #[test]
    fn policy_configuration_changes_use_independent_counters() {
        let store = with_clock(
            MemoryStoreConfig::new(2)
                .unwrap()
                .with_shard_count(1)
                .unwrap(),
            ManualClock::default(),
        );
        let strict = policy("auth.login", "client", 1, Duration::from_mins(1));
        let relaxed = policy("auth.login", "client", 2, Duration::from_mins(1));
        let key = subject(1);

        assert!(
            store
                .check(&Check::new(key.bind(&strict)))
                .unwrap()
                .permits_request()
        );
        assert!(
            store
                .check(&Check::new(key.bind(&relaxed)))
                .unwrap()
                .permits_request()
        );
        assert_eq!(store.stats().unwrap().entries(), 2);
    }

    mod capacity;
}
