use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use runlimit_core::{
    AdmissionOperation, AdmissionOutcome, Allowance, Capacity, CapacityObservation, Check,
    CleanupOutcome, ConsumptionStatus, FixedWindowPolicy, GcraPolicy, Observation, Observer,
    PolicyId, QuotaDenial, ScopeId, SubjectKey,
};

use crate::{
    Clock, MemoryStoreStats, PoisonedShardError, shards::QuotaAlgorithm, shell::StoreShell,
};

#[derive(Clone, Default)]
pub(crate) struct ManualClock(Arc<Mutex<Duration>>);

impl ManualClock {
    pub(crate) fn at(now: Duration) -> Self {
        Self(Arc::new(Mutex::new(now)))
    }

    pub(crate) fn advance(&self, duration: Duration) {
        *self.0.lock().unwrap() += duration;
    }

    pub(crate) fn set(&self, now: Duration) {
        *self.0.lock().unwrap() = now;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        *self.0.lock().unwrap()
    }
}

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
