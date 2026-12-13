use std::{
    sync::{Arc, Barrier, Mutex, OnceLock},
    thread,
    time::Duration,
};

use runlimit_core::{
    AdmissionOperation, AdmissionOutcome, Allowance, BatchDecision, BatchDecisionView, Capacity,
    CapacityObservation, Check, CleanupOutcome, ConsumptionStatus, Decision, DecisionView, Denial,
    FixedWindowPolicy, GcraPolicy, Observation, Observer, PolicyId, QuotaDenial, RateLimitPolicy,
    ScopeId, SubjectKey,
};

use crate::{
    MemoryStoreConfig, MemoryStoreStats, PoisonedShardError, shards::QuotaAlgorithm,
    shell::StoreShell,
};

pub(crate) mod attempts;
mod clock;

pub(crate) use clock::ManualClock;

fn capacity(value: u64) -> Capacity {
    Capacity::new(value).unwrap()
}

pub(crate) fn quota(capacity_value: u64, retry_after: Duration) -> QuotaDenial {
    QuotaDenial::new(capacity(capacity_value), retry_after)
}

pub(crate) fn allowance(
    capacity_value: u64,
    available: u64,
    replenishes_after: Duration,
) -> Allowance {
    Allowance::new(capacity(capacity_value), available, replenishes_after).unwrap()
}

pub(crate) fn fixed_window(
    policy_id: &str,
    scope_id: &str,
    limit: u64,
    window: Duration,
) -> FixedWindowPolicy {
    FixedWindowPolicy::new(
        PolicyId::new(policy_id).unwrap(),
        ScopeId::new(scope_id).unwrap(),
        limit,
        window,
    )
    .unwrap()
}

pub(crate) fn gcra(id: &str, quota: u64, period: Duration, burst_capacity: u64) -> GcraPolicy {
    GcraPolicy::new(
        PolicyId::new(id).unwrap(),
        ScopeId::new("client").unwrap(),
        quota,
        period,
        burst_capacity,
    )
    .unwrap()
}

pub(crate) fn subject(byte: u8) -> SubjectKey {
    SubjectKey::from_digest([byte; 32])
}

pub(crate) fn subjects_for_shard<A: QuotaAlgorithm, C>(
    shell: &StoreShell<A, C>,
    policy: &A::Policy,
    shard_index: usize,
    count: usize,
) -> Vec<SubjectKey> {
    assert!(shard_index < shell.shards().len());
    let mut subjects = Vec::with_capacity(count);

    for value in 0_u64..10_000 {
        let mut digest = [0_u8; 32];
        digest[..8].copy_from_slice(&value.to_le_bytes());
        let candidate = SubjectKey::from_digest(digest);
        let counter_key = Check::new(candidate.bind(policy)).counter_key();
        if shell.shards().shard_index(&counter_key) == shard_index {
            subjects.push(candidate);
            if subjects.len() == count {
                break;
            }
        }
    }

    assert_eq!(
        subjects.len(),
        count,
        "could not find enough subjects for shard {shard_index}"
    );
    subjects
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RecordedOperation {
    Check,
    Batch { batch_size: usize, has_policy: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RecordedObservation {
    Admission {
        operation: RecordedOperation,
        outcome: AdmissionOutcome,
        consumption: ConsumptionStatus,
    },
    Cleanup(usize, CleanupOutcome),
    Capacity(CapacityObservation),
}

impl RecordedObservation {
    pub(crate) fn failure(operation: RecordedOperation) -> Self {
        Self::Admission {
            operation,
            outcome: AdmissionOutcome::Failed,
            consumption: ConsumptionStatus::NotConsumed,
        }
    }
}

#[derive(Default)]
pub(crate) struct RecordingObserver {
    observations: Mutex<Vec<RecordedObservation>>,
    reenter: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl RecordingObserver {
    pub(crate) fn read_stats_on_observe<S: Send + Sync + 'static>(
        &self,
        store: &Arc<S>,
        stats: fn(&S) -> Result<MemoryStoreStats, PoisonedShardError>,
    ) {
        let store = Arc::downgrade(store);
        let read = move || {
            stats(&store.upgrade().unwrap()).expect("observer runs after shard locks release");
        };
        assert!(self.reenter.set(Box::new(read)).is_ok());
    }

    pub(crate) fn take(&self) -> Vec<RecordedObservation> {
        std::mem::take(&mut *self.observations.lock().unwrap())
    }

    pub(crate) fn assert_failed_check_and_batch(&self) {
        assert_eq!(
            self.take(),
            [
                RecordedObservation::failure(RecordedOperation::Check),
                RecordedObservation::failure(RecordedOperation::Batch {
                    batch_size: 1,
                    has_policy: true,
                }),
            ]
        );
    }
}

impl Observer for RecordingObserver {
    fn observe(&self, observation: &Observation<'_>) {
        if let Some(read_stats) = self.reenter.get() {
            read_stats();
        }
        let event = match observation {
            Observation::Admission(admission) => RecordedObservation::Admission {
                operation: match admission.operation() {
                    AdmissionOperation::Check { .. } => RecordedOperation::Check,
                    AdmissionOperation::Batch { batch_size, policy } => RecordedOperation::Batch {
                        batch_size,
                        has_policy: policy.is_some(),
                    },
                },
                outcome: admission.outcome(),
                consumption: admission.consumption(),
            },
            Observation::Cleanup(cleanup) => {
                RecordedObservation::Cleanup(cleanup.requested(), cleanup.outcome())
            }
            Observation::Capacity(capacity) => RecordedObservation::Capacity(*capacity),
        };
        self.observations.lock().unwrap().push(event);
    }
}

pub(crate) fn assert_shadow_rollback<'a, P: RateLimitPolicy>(
    policy: &'a P,
    single: impl Fn(&Check<'a, P>) -> Decision,
    batch: impl Fn(&[Check<'a, P>]) -> BatchDecision,
) {
    let exhausted = Check::new(subject(1).bind(policy));
    assert_last_allowance(single(&exhausted));
    for (index, byte) in [(0, 2), (1, 3)] {
        let fresh = Check::new(subject(byte).bind(policy));
        let mut checks = [fresh, fresh];
        checks[index] = exhausted;
        let result = batch(&checks);
        assert!(
            matches!(
                result.view(),
                BatchDecisionView::ShadowDenied {
                    index: denied, batch_size, ..
                } if denied == index && batch_size.get() == checks.len()
            ),
            "{result:?}"
        );
        assert_last_allowance(single(&fresh));
        assert!(matches!(
            single(&fresh).view(),
            DecisionView::ShadowDenied { .. }
        ));
    }
}

fn assert_last_allowance(decision: Decision) {
    assert!(
        matches!(decision.view(), DecisionView::Allowed { allowance } if allowance.available() == 0),
        "{decision:?}"
    );
}

pub(crate) fn assert_shadow_capacity<'a, P: RateLimitPolicy>(
    policy: &'a P,
    single: impl Fn(&Check<'a, P>) -> Decision,
) {
    assert_last_allowance(single(&Check::new(subject(1).bind(policy))));
    assert_storage_denial(single(&Check::new(subject(2).bind(policy))));
}

fn assert_storage_denial(decision: Decision) {
    assert!(
        matches!(
            decision.view(),
            DecisionView::Denied {
                denial: Denial::StorageCapacity { .. }
            }
        ),
        "{decision:?}"
    );
}

pub(crate) fn bounded_cleanup_config() -> MemoryStoreConfig {
    MemoryStoreConfig::new(3)
        .unwrap()
        .with_shard_count(1)
        .unwrap()
        .with_max_expired_removals_per_check(1)
        .unwrap()
}

pub(crate) fn fill_and_expire(
    clock: &ManualClock,
    lifetime: Duration,
    check: impl Fn(u8) -> Decision,
) {
    for byte in 1..=3 {
        assert!(check(byte).permits_request());
    }
    assert_storage_denial(check(4));
    clock.advance(lifetime);
}

pub(crate) fn assert_concurrent_quota(
    attempts: usize,
    capacity: usize,
    check: impl Fn() -> Decision + Sync,
) {
    let barrier = Barrier::new(attempts);
    thread::scope(|scope| {
        // Joining a lazy iterator of spawns would run each check serially.
        let handles: Vec<_> = (0..attempts)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    check()
                })
            })
            .collect();
        let mut allowed = 0;
        for handle in handles {
            let decision = handle.join().expect("admission thread does not panic");
            match decision.view() {
                DecisionView::Allowed { .. } => allowed += 1,
                DecisionView::Denied {
                    denial: Denial::QuotaExceeded(_),
                } => {}
                other => panic!("unexpected admission outcome {other:?}"),
            }
        }
        assert_eq!(allowed, capacity);
    });
}
