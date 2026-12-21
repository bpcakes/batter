use std::sync::Mutex;

use runlimit_core::{
    AdmissionOperation, AdmissionOutcome, CleanupOutcome, ConsumptionStatus, Observation, Observer,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    Check(AdmissionOutcome, ConsumptionStatus),
    Batch {
        batch_size: usize,
        has_policy: bool,
        outcome: AdmissionOutcome,
        consumption: ConsumptionStatus,
    },
    Cleanup(usize, CleanupOutcome),
    Capacity,
}

pub(crate) const EMPTY_BATCH_AND_CLEANUP: [Event; 2] = [
    Event::Batch {
        batch_size: 0,
        has_policy: false,
        outcome: AdmissionOutcome::Failed,
        consumption: ConsumptionStatus::NotConsumed,
    },
    Event::Cleanup(0, CleanupOutcome::Confirmed { removed: 0 }),
];

#[derive(Default)]
pub(crate) struct RecordingObserver(Mutex<Vec<Event>>);

impl RecordingObserver {
    pub(crate) fn take(&self) -> Vec<Event> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl Observer for RecordingObserver {
    fn observe(&self, observation: &Observation<'_>) {
        let event = match observation {
            Observation::Admission(admission) => {
                let outcome = admission.outcome();
                let consumption = admission.consumption();
                match admission.operation() {
                    AdmissionOperation::Check { .. } => Event::Check(outcome, consumption),
                    AdmissionOperation::Batch { batch_size, policy } => Event::Batch {
                        batch_size,
                        has_policy: policy.is_some(),
                        outcome,
                        consumption,
                    },
                }
            }
            Observation::Cleanup(cleanup) => Event::Cleanup(cleanup.requested(), cleanup.outcome()),
            Observation::Capacity(_) => Event::Capacity,
        };
        self.0.lock().unwrap().push(event);
    }
}
