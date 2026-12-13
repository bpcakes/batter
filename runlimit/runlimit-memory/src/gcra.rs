use std::{fmt, sync::Arc};

use runlimit_core::{
    BatchDecision, Check, Decision, GcraPolicy, Limiter, Observer, gcra::ArithmeticOverflow,
};
use thiserror::Error;

use crate::{
    Clock, MemoryBatchError, MemoryStoreConfig, MemoryStoreStats, PoisonedShardError, SystemClock,
    shards::{BatchSessionError, CheckSessionError},
    shell::{ShellBuilder, StoreAlgorithm, StoreShell},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Entry {
    tat_scaled: u128,
}

mod gcra_algorithm {
    use runlimit_core::{
        Allowance, Check, CounterKey, GcraPolicy,
        gcra::{ArithmeticOverflow, Evaluation as CoreEvaluation, PendingAllowance, evaluate},
    };

    use super::Entry;
    use crate::shards::{EntryWrite, PendingToken, QuotaAlgorithm, QuotaEvaluation, Shard};

    pub(crate) struct GcraAlgorithm;

    pub(crate) struct PendingConsumption {
        counter_key: CounterKey,
        pending: PendingAllowance,
    }

    impl PendingToken for PendingConsumption {
        type Entry = Entry;

        fn into_write(self) -> EntryWrite<Entry> {
            EntryWrite::Replace {
                entry: Entry {
                    tat_scaled: self.pending.tat_scaled,
                },
                expires_at_millis: self.pending.expires_at_millis,
            }
        }

        fn counter_key(&self) -> CounterKey {
            self.counter_key
        }

        fn allowance(&self) -> Allowance {
            self.pending.allowance
        }
    }

    impl QuotaAlgorithm for GcraAlgorithm {
        type Policy = GcraPolicy;
        type Entry = Entry;
        type Token = PendingConsumption;
        type EvalError = ArithmeticOverflow;

        fn evaluate(
            shard: &Shard<Self::Entry>,
            check: &Check<'_, Self::Policy>,
            now_millis: u128,
        ) -> Result<QuotaEvaluation<Self::Token>, Self::EvalError> {
            let counter_key = check.counter_key();
            let active_tat = shard
                .active_entry(counter_key, now_millis)
                .map(|(entry, _)| entry.tat_scaled);
            match evaluate(check, now_millis, active_tat)? {
                CoreEvaluation::Allowed(pending) => {
                    Ok(QuotaEvaluation::Allowed(PendingConsumption {
                        counter_key,
                        pending,
                    }))
                }
                CoreEvaluation::Denied(denial) => Ok(QuotaEvaluation::Denied(denial)),
            }
        }
    }
}

pub(crate) use gcra_algorithm::GcraAlgorithm;

/// Failure of a single GCRA memory-store check.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum GcraCheckError {
    /// The target shard was poisoned and remains unavailable.
    #[error(transparent)]
    PoisonedShard(#[from] PoisonedShardError),
    /// Exact GCRA arithmetic could not represent the clock-relative state.
    #[error("GCRA arithmetic exceeded the supported exact range")]
    ArithmeticOverflow,
}

/// Failure of a GCRA memory-store atomic batch.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum GcraBatchError {
    /// The shared bounded memory store rejected the batch.
    #[error(transparent)]
    Store(#[from] MemoryBatchError),
    /// Exact GCRA arithmetic could not represent the clock-relative state.
    #[error("GCRA arithmetic exceeded the supported exact range")]
    ArithmeticOverflow,
}

impl From<PoisonedShardError> for GcraBatchError {
    fn from(error: PoisonedShardError) -> Self {
        Self::Store(MemoryBatchError::PoisonedShard(error))
    }
}

impl StoreAlgorithm for GcraAlgorithm {
    type CheckError = GcraCheckError;
    type CheckAllError = GcraBatchError;

    fn check_error(error: CheckSessionError<ArithmeticOverflow>) -> GcraCheckError {
        match error {
            CheckSessionError::PoisonedShard(poisoned) => GcraCheckError::PoisonedShard(poisoned),
            CheckSessionError::Evaluation(ArithmeticOverflow) => GcraCheckError::ArithmeticOverflow,
        }
    }

    fn check_all_error(error: BatchSessionError<ArithmeticOverflow>) -> GcraBatchError {
        match error {
            BatchSessionError::Store(store) => GcraBatchError::Store(store),
            BatchSessionError::Evaluation(ArithmeticOverflow) => GcraBatchError::ArithmeticOverflow,
        }
    }
}

/// A hard-bounded, process-local generic-cell-rate-algorithm store.
///
/// Each key occupies one constant-size entry. The store refuses to evict
/// active entries, performs bounded cleanup per check, and preserves atomic
/// all-or-nothing batches in caller order.
///
/// If application code panics while a shard is locked, that shard remains
/// poisoned and every later operation touching it fails closed with
/// [`PoisonedShardError`]. [`GcraStore::recover_poisoned`] is an explicit
/// availability tradeoff: it restores poisoned shards by discarding their
/// counters rather than trusting state whose consistency is unknown.
pub struct GcraStore<C = SystemClock> {
    shell: StoreShell<GcraAlgorithm, C>,
}

/// Builds an empty [`GcraStore`] with its clock chosen before any quota state
/// exists.
///
/// Clock readings are coordinates for every timestamp stored in the shards,
/// so the clock is part of the store's identity rather than mutable runtime
/// configuration. A built store therefore exposes no clock-replacement API.
///
/// ```compile_fail,E0599
/// use std::time::Duration;
/// use runlimit_memory::{Clock, GcraStore, MemoryStoreConfig};
///
/// struct TestClock;
/// impl Clock for TestClock {
///     fn now(&self) -> Duration { Duration::ZERO }
/// }
///
/// let store = GcraStore::new(MemoryStoreConfig::new(1)?);
/// let store = store.with_clock(TestClock);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub struct GcraStoreBuilder<C = SystemClock> {
    shell: ShellBuilder<C>,
}

impl<C> fmt::Debug for GcraStore<C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.shell.fmt_debug("GcraStore", formatter)
    }
}

impl GcraStore<SystemClock> {
    /// Creates a store using the system monotonic clock.
    pub fn new(config: MemoryStoreConfig) -> Self {
        Self::builder(config).build()
    }

    /// Begins constructing an empty store.
    ///
    /// Use [`GcraStoreBuilder::with_clock`] before [`GcraStoreBuilder::build`]
    /// when deterministic time is required. Once built, the store's clock
    /// cannot be replaced because its counters contain timestamps in that
    /// clock's coordinate system.
    pub fn builder(config: MemoryStoreConfig) -> GcraStoreBuilder<SystemClock> {
        GcraStoreBuilder {
            shell: ShellBuilder::new(config),
        }
    }
}

impl<C> GcraStoreBuilder<C> {
    /// Returns this builder with a caller-supplied monotonic clock.
    pub fn with_clock<D: Clock>(self, clock: D) -> GcraStoreBuilder<D> {
        GcraStoreBuilder {
            shell: self.shell.with_clock(clock),
        }
    }
}

impl<C: Clock> GcraStoreBuilder<C> {
    /// Builds an empty store whose timestamps use the selected clock.
    pub fn build(self) -> GcraStore<C> {
        GcraStore {
            shell: self.shell.build(),
        }
    }
}

impl<C> GcraStore<C> {
    /// Returns this store with an operational observer.
    ///
    /// Observer callbacks run after internal locks are released. A callback
    /// panic is isolated and cannot change the admission result.
    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.shell.set_observer(observer);
        self
    }
}

impl<C: Clock> GcraStore<C> {
    /// Evaluates and, when allowed, consumes one GCRA check.
    ///
    /// # Errors
    ///
    /// Fails closed when the target shard is poisoned or exact arithmetic
    /// cannot represent the caller-supplied clock value.
    pub fn check(&self, check: &Check<'_, GcraPolicy>) -> Result<Decision, GcraCheckError> {
        self.shell.check(check)
    }

    /// Evaluates a nonempty atomic batch of GCRA checks.
    ///
    /// Allowed decisions preserve input order. A denied or shadow-denied batch
    /// consumes no quota.
    ///
    /// # Errors
    ///
    /// Fails closed for empty or otherwise invalid batches, poisoned shards,
    /// an unsatisfiable per-shard batch, or arithmetic overflow.
    pub fn check_all(
        &self,
        checks: &[Check<'_, GcraPolicy>],
    ) -> Result<BatchDecision, GcraBatchError> {
        self.shell.check_all(checks)
    }

    /// Returns current storage usage.
    ///
    /// # Errors
    ///
    /// Returns an error if a shard is poisoned.
    pub fn stats(&self) -> Result<MemoryStoreStats, PoisonedShardError> {
        self.shell.stats()
    }

    /// Removes every stored counter.
    ///
    /// # Errors
    ///
    /// Returns an error if a shard is poisoned.
    pub fn clear(&self) -> Result<(), PoisonedShardError> {
        self.shell.clear()
    }

    /// Rebuilds every poisoned shard and returns the number recovered.
    ///
    /// A poisoned shard's internal consistency is unknown, so recovery
    /// discards all counters in that shard before clearing its mutex poison
    /// flag. This can admit requests that the discarded counters would have
    /// denied. Healthy shards and their active counters are left unchanged.
    ///
    /// Until this method is called, operations touching a poisoned shard
    /// continue to fail closed with [`PoisonedShardError`].
    /// Recovery is safe to invoke through an [`std::sync::Arc`]. It locks every
    /// shard in index order before changing any of them, so concurrent checks
    /// observe either the pre-recovery poisoned store or the complete recovered
    /// state, never a partially reopened multi-shard store.
    pub fn recover_poisoned(&self) -> usize {
        self.shell.recover_poisoned()
    }
}

impl<C: Clock> Limiter for GcraStore<C> {
    type Policy = GcraPolicy;
    type CheckError = GcraCheckError;
    type CheckAllError = GcraBatchError;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the async body defers the synchronous check to first poll, as `Limiter` \
                  requires; `future::ready` would evaluate it eagerly"
    )]
    async fn check(&self, check: &Check<'_, Self::Policy>) -> Result<Decision, Self::CheckError> {
        GcraStore::check(self, check)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the async body defers the synchronous check to first poll, as `Limiter` \
                  requires; `future::ready` would evaluate it eagerly"
    )]
    async fn check_all(
        &self,
        checks: &[Check<'_, Self::Policy>],
    ) -> Result<BatchDecision, Self::CheckAllError> {
        GcraStore::check_all(self, checks)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Barrier},
        thread,
        time::Duration,
    };

    use runlimit_core::{
        AdmissionOutcome, BatchDecision, BatchDecisionView, BatchError, CapacityObservation, Check,
        CleanupOutcome, ConsumptionStatus, Decision, DecisionView, Denial, GcraPolicy, MAX_LIMIT,
        QuotaMode,
    };

    use super::{GcraBatchError, GcraCheckError, GcraStore};
    use crate::{Clock, MemoryBatchError, MemoryStoreConfig, PoisonedShardError};

    use crate::test_support::{
        ManualClock, RecordedObservation, RecordedOperation, RecordingObserver, allowance,
        gcra as policy, quota, subject, subjects_for_shard,
    };

    fn with_clock<C: Clock>(config: MemoryStoreConfig, clock: C) -> GcraStore<C> {
        GcraStore::builder(config).with_clock(clock).build()
    }

    #[derive(Clone, Copy, Debug)]
    struct ReferenceBucket {
        quota: u128,
        period_millis: u128,
        capacity: u64,
        tokens_scaled: u128,
        last_millis: u64,
    }

    impl ReferenceBucket {
        fn new(quota: u64, period_millis: u64, capacity: u64) -> Self {
            Self {
                quota: u128::from(quota),
                period_millis: u128::from(period_millis),
                capacity,
                tokens_scaled: u128::from(capacity) * u128::from(period_millis),
                last_millis: 0,
            }
        }

        fn check(&mut self, now_millis: u64, cost: u64) -> Decision {
            assert!(now_millis >= self.last_millis);
            let maximum = u128::from(self.capacity) * self.period_millis;
            let elapsed = u128::from(now_millis - self.last_millis);
            self.tokens_scaled = maximum.min(self.tokens_scaled + elapsed * self.quota);
            self.last_millis = now_millis;

            let requested = u128::from(cost) * self.period_millis;
            if requested > self.tokens_scaled {
                return Decision::denied(quota(
                    self.capacity,
                    reference_duration(reference_div_ceil(
                        requested - self.tokens_scaled,
                        self.quota,
                    )),
                ));
            }

            self.tokens_scaled -= requested;
            Decision::allowed(allowance(
                self.capacity,
                u64::try_from(self.tokens_scaled / self.period_millis)
                    .expect("reference availability fits the configured capacity"),
                reference_duration(reference_div_ceil(maximum - self.tokens_scaled, self.quota)),
            ))
        }
    }

    fn reference_div_ceil(numerator: u128, denominator: u128) -> u128 {
        numerator.div_ceil(denominator)
    }

    fn reference_duration(millis: u128) -> Duration {
        Duration::from_millis(
            u64::try_from(millis).expect("small reference-model durations fit in u64"),
        )
    }

    #[test]
    fn matches_rational_token_bucket_reference_across_small_parameter_space() {
        for quota in 1_u64..=5 {
            for period_millis in 1_u64..=10 {
                for capacity in 1_u64..=5 {
                    let clock = ManualClock::default();
                    let store = with_clock(MemoryStoreConfig::new(1).unwrap(), clock.clone());
                    let id = format!("reference.{quota}.{period_millis}.{capacity}");
                    let policy = policy(&id, quota, Duration::from_millis(period_millis), capacity);
                    let mut reference = ReferenceBucket::new(quota, period_millis, capacity);
                    let mut now_millis = 0_u64;

                    for step in 0_u64..40 {
                        now_millis += match step % 5 {
                            0 | 2 => 0,
                            1 => 1,
                            3 => 2,
                            _ => 3,
                        };
                        clock.set(Duration::from_millis(now_millis));
                        let cost = 1 + (step * 7 + quota + period_millis) % capacity;
                        let expected = reference.check(now_millis, cost);
                        let actual = store
                            .check(
                                &Check::new(subject(1).bind(&policy))
                                    .with_cost(cost)
                                    .unwrap(),
                            )
                            .unwrap();

                        assert_eq!(
                            actual, expected,
                            "quota={quota}, period={period_millis}ms, capacity={capacity}, \
                             step={step}, now={now_millis}ms, cost={cost}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn quota_three_per_ten_millis_rounds_fractional_boundaries_up() {
        let clock = ManualClock::default();
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), clock.clone());
        let policy = policy("api.fractional", 3, Duration::from_millis(10), 4);
        let subject = subject(1);

        assert_eq!(
            store.check(&Check::new(subject.bind(&policy)).with_cost(4).unwrap()),
            Ok(Decision::allowed(allowance(
                4,
                0,
                Duration::from_millis(14)
            )))
        );
        clock.set(Duration::from_millis(3));
        assert_eq!(
            store.check(&Check::new(subject.bind(&policy))),
            Ok(Decision::denied(quota(4, Duration::from_millis(1))))
        );
        clock.set(Duration::from_millis(4));
        assert_eq!(
            store.check(&Check::new(subject.bind(&policy))),
            Ok(Decision::allowed(allowance(
                4,
                0,
                Duration::from_millis(13)
            )))
        );
    }

    #[test]
    fn quota_above_period_milliseconds_replenishes_multiple_units_per_tick() {
        let clock = ManualClock::default();
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), clock.clone());
        let policy = policy("api.fast", 10, Duration::from_millis(1), 12);
        let subject = subject(1);

        assert_eq!(
            store.check(&Check::new(subject.bind(&policy)).with_cost(12).unwrap()),
            Ok(Decision::allowed(allowance(
                12,
                0,
                Duration::from_millis(2)
            )))
        );
        assert_eq!(
            store.check(&Check::new(subject.bind(&policy))),
            Ok(Decision::denied(quota(12, Duration::from_millis(1))))
        );
        clock.set(Duration::from_millis(1));
        assert_eq!(
            store.check(&Check::new(subject.bind(&policy)).with_cost(10).unwrap()),
            Ok(Decision::allowed(allowance(
                12,
                0,
                Duration::from_millis(2)
            )))
        );
    }

    #[test]
    fn weighted_burst_refills_at_exact_integer_boundaries() {
        let clock = ManualClock::default();
        let store = with_clock(MemoryStoreConfig::new(8).unwrap(), clock.clone());
        let policy = policy("api.read", 2, Duration::from_secs(1), 4);
        let check = Check::new(subject(1).bind(&policy)).with_cost(3).unwrap();

        assert_eq!(
            store.check(&check),
            Ok(Decision::allowed(allowance(
                4,
                1,
                Duration::from_millis(1_500)
            )))
        );
        assert_eq!(
            store.check(&Check::new(subject(1).bind(&policy))),
            Ok(Decision::allowed(allowance(4, 0, Duration::from_secs(2))))
        );
        assert_eq!(
            store.check(&Check::new(subject(1).bind(&policy))),
            Ok(Decision::denied(quota(4, Duration::from_millis(500))))
        );

        clock.advance(Duration::from_millis(499));
        assert_eq!(
            store.check(&Check::new(subject(1).bind(&policy))),
            Ok(Decision::denied(quota(4, Duration::from_millis(1))))
        );
        clock.advance(Duration::from_millis(1));
        assert_eq!(
            store.check(&Check::new(subject(1).bind(&policy))),
            Ok(Decision::allowed(allowance(4, 0, Duration::from_secs(2))))
        );

        clock.advance(Duration::from_secs(2));
        assert_eq!(
            store.check(&Check::new(subject(1).bind(&policy))),
            Ok(Decision::allowed(allowance(
                4,
                3,
                Duration::from_millis(500)
            )))
        );
    }

    #[test]
    fn regressing_clocks_cannot_refill_quota_early() {
        let clock = ManualClock::default();
        clock.set(Duration::from_secs(10));
        let store = with_clock(MemoryStoreConfig::new(2).unwrap(), clock.clone());
        let policy = policy("api.write", 1, Duration::from_secs(1), 1);
        let check = Check::new(subject(1).bind(&policy));

        assert!(store.check(&check).unwrap().permits_request());
        clock.set(Duration::from_secs(1));
        assert_eq!(
            store.check(&check),
            Ok(Decision::denied(quota(1, Duration::from_secs(1))))
        );
    }

    #[test]
    fn bounded_expiry_cleanup_releases_hard_capacity() {
        let clock = ManualClock::default();
        let config = MemoryStoreConfig::new(3)
            .unwrap()
            .with_max_expired_removals_per_check(1)
            .unwrap();
        let store = with_clock(config, clock.clone());
        let policy = policy("api.read", 1, Duration::from_millis(10), 1);

        for byte in 1..=3 {
            assert!(
                store
                    .check(&Check::new(subject(byte).bind(&policy)))
                    .unwrap()
                    .permits_request()
            );
        }
        assert!(
            !store
                .check(&Check::new(subject(4).bind(&policy)))
                .unwrap()
                .permits_request()
        );

        clock.advance(Duration::from_millis(10));
        assert!(
            store
                .check(&Check::new(subject(4).bind(&policy)))
                .unwrap()
                .permits_request()
        );
        assert_eq!(store.stats().unwrap().entries(), 3);
    }

    #[test]
    fn concurrent_same_key_checks_consume_exactly_one_burst() {
        const ATTEMPTS: usize = 32;
        const BURST: usize = 7;

        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default());
        let policy = policy(
            "api.concurrent",
            1,
            Duration::from_mins(1),
            u64::try_from(BURST).unwrap(),
        );
        let check = Check::new(subject(1).bind(&policy));
        let barrier = Arc::new(Barrier::new(ATTEMPTS + 1));

        let decisions = thread::scope(|scope| {
            let mut handles = Vec::with_capacity(ATTEMPTS);
            let store_ref = &store;
            for _ in 0..ATTEMPTS {
                let barrier = Arc::clone(&barrier);
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    store_ref.check(&check).unwrap()
                }));
            }
            barrier.wait();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("admission thread does not panic"))
                .collect::<Vec<_>>()
        });

        assert_eq!(
            decisions
                .iter()
                .filter(|decision| matches!(decision.view(), DecisionView::Allowed { .. }))
                .count(),
            BURST
        );
        assert_eq!(
            decisions
                .iter()
                .filter(|decision| {
                    matches!(
                        decision.view(),
                        DecisionView::Denied {
                            denial: Denial::QuotaExceeded(_),
                        }
                    )
                })
                .count(),
            ATTEMPTS - BURST
        );
        assert_eq!(store.stats().unwrap().entries(), 1);
    }

    #[test]
    fn allowed_batches_return_exact_decisions_in_input_order() {
        let store = with_clock(MemoryStoreConfig::new(2).unwrap(), ManualClock::default());
        let slow = policy("api.slow", 1, Duration::from_millis(10), 3);
        let fast = policy("api.fast", 4, Duration::from_millis(10), 5);
        let checks = [
            Check::new(subject(1).bind(&fast)).with_cost(3).unwrap(),
            Check::new(subject(1).bind(&slow)).with_cost(2).unwrap(),
        ];

        assert_eq!(
            store.check_all(&checks),
            Ok(BatchDecision::allowed(vec![
                allowance(5, 2, Duration::from_millis(8)),
                allowance(3, 1, Duration::from_millis(20)),
            ])
            .unwrap())
        );
    }

    #[test]
    fn enforced_quota_denial_rolls_back_earlier_batch_members() {
        let store = with_clock(MemoryStoreConfig::new(3).unwrap(), ManualClock::default());
        let policy = policy("api.quota-rollback", 1, Duration::from_millis(100), 1);
        let exhausted = Check::new(subject(1).bind(&policy));
        let earlier = Check::new(subject(2).bind(&policy));
        assert!(store.check(&exhausted).unwrap().permits_request());

        let result = store.check_all(&[earlier, exhausted]).unwrap();
        assert!(matches!(
            result.view(),
            BatchDecisionView::Denied {
                index: 1,
                batch_size,
                denial: Denial::QuotaExceeded(_),
            } if batch_size.get() == 2
        ));
        assert!(
            store.check(&earlier).unwrap().permits_request(),
            "a quota-denied batch must not consume an earlier member"
        );
    }

    #[test]
    fn storage_capacity_denial_rolls_back_earlier_batch_members() {
        let store = with_clock(MemoryStoreConfig::new(2).unwrap(), ManualClock::default());
        let policy = policy("api.capacity-rollback", 1, Duration::from_millis(100), 2);
        let earlier = Check::new(subject(1).bind(&policy));
        let occupying = Check::new(subject(2).bind(&policy));
        let new_key = Check::new(subject(3).bind(&policy));
        assert!(store.check(&earlier).unwrap().permits_request());
        assert!(store.check(&occupying).unwrap().permits_request());

        let result = store.check_all(&[earlier, new_key]).unwrap();
        assert!(matches!(
            result.view(),
            BatchDecisionView::Denied {
                index: 1,
                batch_size,
                denial: Denial::StorageCapacity { .. },
            } if batch_size.get() == 2
        ));
        assert!(
            store.check(&earlier).unwrap().permits_request(),
            "a capacity-denied batch must not consume an earlier member"
        );
    }

    #[test]
    fn unsatisfiable_batch_uses_shared_topology_preflight_without_mutation() {
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default());
        let policy = policy("api.unsatisfiable", 1, Duration::from_secs(1), 1);
        let checks = [
            Check::new(subject(1).bind(&policy)),
            Check::new(subject(2).bind(&policy)),
        ];

        assert_eq!(
            store.check_all(&checks),
            Err(GcraBatchError::Store(
                MemoryBatchError::BatchExceedsShardCapacity {
                    shard_index: 0,
                    key_count: 2,
                    capacity: 1,
                }
            ))
        );
        assert_eq!(store.stats().unwrap().entries(), 0);
    }

    #[test]
    fn atomic_batches_preserve_order_and_roll_back_on_shadow_denial() {
        let store = with_clock(MemoryStoreConfig::new(8).unwrap(), ManualClock::default());
        let shadow =
            policy("api.read", 1, Duration::from_secs(1), 1).with_quota_mode(QuotaMode::Shadow);
        let first = Check::new(subject(1).bind(&shadow));
        let second = Check::new(subject(2).bind(&shadow));

        assert!(store.check(&first).unwrap().permits_request());
        let result = store.check_all(&[first, second]).unwrap();
        assert!(matches!(
            result.view(),
            BatchDecisionView::ShadowDenied {
                index: 0,
                batch_size,
                ..
            } if batch_size.get() == 2
        ));
        assert!(
            store.check(&second).unwrap().permits_request(),
            "a shadow-denied batch must not consume any member"
        );
    }

    #[test]
    fn storage_capacity_is_enforced_for_shadow_policies() {
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default());
        let shadow =
            policy("api.read", 1, Duration::from_secs(1), 1).with_quota_mode(QuotaMode::Shadow);

        assert!(
            store
                .check(&Check::new(subject(1).bind(&shadow)))
                .unwrap()
                .permits_request()
        );
        let decision = store.check(&Check::new(subject(2).bind(&shadow))).unwrap();
        assert!(matches!(
            decision.view(),
            DecisionView::Denied {
                denial: Denial::StorageCapacity { .. },
            }
        ));
    }

    #[test]
    fn batch_observers_run_after_unlock_in_sorted_shard_order() {
        let observer = Arc::new(RecordingObserver::default());
        let config = MemoryStoreConfig::new(2)
            .unwrap()
            .with_shard_count(2)
            .unwrap();
        let store =
            Arc::new(with_clock(config, ManualClock::default()).with_observer(observer.clone()));
        observer.read_stats_on_observe(&store, GcraStore::stats);
        let policy = policy("api.observed-batch", 1, Duration::from_secs(1), 1);
        let subject_for_shard = |target| subjects_for_shard(&store.shell, &policy, target, 1)[0];
        let checks = [
            Check::new(subject_for_shard(1).bind(&policy)),
            Check::new(subject_for_shard(0).bind(&policy)),
        ];

        assert!(matches!(
            store.check_all(&checks).unwrap().view(),
            BatchDecisionView::Allowed { .. }
        ));
        let cleanup = RecordedObservation::Cleanup(8, CleanupOutcome::Confirmed { removed: 0 });
        assert_eq!(
            observer.take(),
            [
                cleanup,
                RecordedObservation::Capacity(CapacityObservation::new(1, 1, 0)),
                cleanup,
                RecordedObservation::Capacity(CapacityObservation::new(1, 1, 1)),
                RecordedObservation::Admission {
                    operation: RecordedOperation::Batch {
                        batch_size: 2,
                        has_policy: false
                    },
                    outcome: AdmissionOutcome::Allowed,
                    consumption: ConsumptionStatus::Consumed,
                },
            ]
        );
    }

    #[test]
    fn extreme_clock_values_fail_closed_without_mutation() {
        let store = with_clock(
            MemoryStoreConfig::new(1).unwrap(),
            ManualClock::at(Duration::MAX),
        );
        let policy = policy("api.read", MAX_LIMIT, Duration::from_millis(1), 1);
        let check = Check::new(subject(1).bind(&policy));

        assert_eq!(store.check(&check), Err(GcraCheckError::ArithmeticOverflow));
        assert_eq!(store.stats().unwrap().entries(), 0);
    }

    #[test]
    fn failed_gcra_checks_and_one_check_batches_keep_policy_metadata() {
        let observer = Arc::new(RecordingObserver::default());
        let store = with_clock(
            MemoryStoreConfig::new(1).unwrap(),
            ManualClock::at(Duration::MAX),
        )
        .with_observer(observer.clone());
        let policy = policy(
            "api.observed-overflow",
            MAX_LIMIT,
            Duration::from_millis(1),
            1,
        );
        let check = Check::new(subject(1).bind(&policy));

        assert_eq!(store.check(&check), Err(GcraCheckError::ArithmeticOverflow));
        assert_eq!(
            store.check_all(&[check]),
            Err(GcraBatchError::ArithmeticOverflow)
        );
        observer.assert_failed_check_and_batch();
    }

    #[test]
    fn arithmetic_preflight_preserves_expired_entries_and_emits_only_failure() {
        let clock = ManualClock::default();
        let observer = Arc::new(RecordingObserver::default());
        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), clock.clone())
            .with_observer(observer.clone());
        let ordinary = policy("api.ordinary", 1, Duration::from_millis(1), 1);
        assert!(
            store
                .check(&Check::new(subject(1).bind(&ordinary)))
                .unwrap()
                .permits_request()
        );
        observer.take();

        clock.set(Duration::MAX);
        let overflowing = policy("api.overflowing", MAX_LIMIT, Duration::from_millis(1), 1);
        assert_eq!(
            store.check(&Check::new(subject(2).bind(&overflowing))),
            Err(GcraCheckError::ArithmeticOverflow)
        );
        assert_eq!(
            store.stats().unwrap().entries(),
            1,
            "arithmetic preflight must fail before pruning the now-expired entry"
        );
        assert_eq!(
            observer.take(),
            [RecordedObservation::failure(RecordedOperation::Check)]
        );
    }

    #[test]
    fn later_batch_overflow_supersedes_an_earlier_denial_without_effects() {
        let observer = Arc::new(RecordingObserver::default());
        let store = with_clock(
            MemoryStoreConfig::new(2).unwrap(),
            ManualClock::at(Duration::MAX),
        )
        .with_observer(observer.clone());
        let limited = policy("api.limited", 1, Duration::from_millis(1), 1);
        let exhausted = Check::new(subject(1).bind(&limited));
        assert!(store.check(&exhausted).unwrap().permits_request());
        observer.take();

        let overflowing = policy("api.overflowing", MAX_LIMIT, Duration::from_millis(1), 1);
        let later = Check::new(subject(2).bind(&overflowing));
        assert_eq!(
            store.check_all(&[exhausted, later]),
            Err(GcraBatchError::ArithmeticOverflow),
            "a later arithmetic failure must supersede an earlier quota denial"
        );
        assert_eq!(
            store.stats().unwrap().entries(),
            1,
            "arithmetic preflight must not clean up or insert entries"
        );
        assert_eq!(
            observer.take(),
            [RecordedObservation::failure(RecordedOperation::Batch {
                batch_size: 2,
                has_policy: false
            })]
        );
    }

    #[test]
    fn empty_batches_fail_closed() {
        let store = GcraStore::new(MemoryStoreConfig::new(1).unwrap());

        assert_eq!(
            store.check_all(&[]),
            Err(GcraBatchError::Store(MemoryBatchError::InvalidBatch(
                BatchError::EmptyBatch
            )))
        );
    }

    #[test]
    fn poisoned_shards_fail_single_checks_with_the_bare_error() {
        let store = GcraStore::new(MemoryStoreConfig::new(1).unwrap());
        let policy = policy("api.poisoned", 1, Duration::from_secs(1), 1);
        let check = Check::new(subject(1).bind(&policy));
        let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = store.shell.shards().shard(0).lock().unwrap();
            panic!("poison the only shard");
        }));
        assert!(panic_result.is_err());

        assert_eq!(
            store.check(&check),
            Err(GcraCheckError::PoisonedShard(PoisonedShardError {
                shard_index: 0
            }))
        );
        assert_eq!(
            store.check_all(&[check]),
            Err(GcraBatchError::Store(MemoryBatchError::PoisonedShard(
                PoisonedShardError { shard_index: 0 }
            )))
        );
        assert_eq!(store.stats(), Err(PoisonedShardError { shard_index: 0 }));
        assert_eq!(store.recover_poisoned(), 1);
        assert!(store.check(&check).unwrap().permits_request());
    }

    #[test]
    fn generic_limiter_contract_selects_gcra_policy() {
        fn accepts_gcra_limiter<L: runlimit_core::Limiter<Policy = GcraPolicy>>(_limiter: &L) {}

        let store = with_clock(MemoryStoreConfig::new(1).unwrap(), ManualClock::default());
        accepts_gcra_limiter(&store);
    }
}
