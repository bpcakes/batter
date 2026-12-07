//! Integer-owned, bounded bulkhead snapshots. Recorder handles belong to the
//! observing call; permits keep them through blocking execution on other threads.

use super::{
    BULKHEAD_DECISIONS, NAME_VALUES, NameDomain,
    facade::{Gauge, Histogram},
    keys::{KeyCache, METADATA, increment, index_of},
    names::{NameLabel, NameTable},
};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::time::Instant;

/// Configured capacity of live bulkheads that have been observed at least once.
pub const BULKHEAD_CAPACITY: &str = "batter_bulkhead_capacity";
/// Permits retained through complete async work or blocking closure destruction.
pub const BULKHEAD_OCCUPIED: &str = "batter_bulkhead_occupied";
/// Acquisitions whose native semaphore future has returned `Pending`.
pub const BULKHEAD_WAITERS: &str = "batter_bulkhead_waiters";
/// Seconds from first pending acquisition until resolution or abandonment.
pub const BULKHEAD_WAIT_DURATION: &str = "batter_bulkhead_wait_duration_seconds";
/// Admission decisions by bounded bulkhead identity.
pub const BULKHEAD_NAMED_DECISIONS: &str = "batter_bulkhead_decisions_total";

static NAMES: NameTable = NameTable::new(NameDomain::Bulkhead);
static CAPACITY: KeyCache<NAME_VALUES> = KeyCache::new(BULKHEAD_CAPACITY);
static OCCUPIED: KeyCache<NAME_VALUES> = KeyCache::new(BULKHEAD_OCCUPIED);
static WAITERS: KeyCache<NAME_VALUES> = KeyCache::new(BULKHEAD_WAITERS);
static WAIT: KeyCache<NAME_VALUES> = KeyCache::new(BULKHEAD_WAIT_DURATION);
static DECISIONS: KeyCache<{ NAME_VALUES * BULKHEAD_DECISIONS.len() }> =
    KeyCache::new(BULKHEAD_NAMED_DECISIONS);
static TOTALS: [Mutex<Totals>; NAME_VALUES] = [const { Mutex::new(Totals::new()) }; NAME_VALUES];

#[derive(Clone, Copy)]
struct Totals {
    capacity: u128,
    occupied: u128,
    waiters: u128,
}

impl Totals {
    const fn new() -> Self {
        Self {
            capacity: 0,
            occupied: 0,
            waiters: 0,
        }
    }
}

#[derive(Clone)]
struct Gauges {
    capacity: Gauge,
    occupied: Gauge,
    waiters: Gauge,
    wait: Histogram,
}

impl Gauges {
    fn new(label: NameLabel) -> Self {
        let labels = [("bulkhead", label.text)];
        super::facade::with_recorder(|recorder| Self {
            capacity: recorder.register_gauge(CAPACITY.key(label.index, labels), &METADATA),
            occupied: recorder.register_gauge(OCCUPIED.key(label.index, labels), &METADATA),
            waiters: recorder.register_gauge(WAITERS.key(label.index, labels), &METADATA),
            wait: recorder.register_histogram(WAIT.key(label.index, labels), &METADATA),
        })
    }

    fn publish(&self, totals: Totals) {
        // Convert only at publication: f64 aggregation itself loses small
        // capacities beside valid large capacities, even producing negatives.
        self.capacity.set(totals.capacity as f64);
        self.occupied.set(totals.occupied as f64);
        self.waiters.set(totals.waiters as f64);
    }
}

struct Registration {
    label: NameLabel,
    capacity: usize,
    last: Mutex<Option<Gauges>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let last = self.last.get_mut().unwrap_or_else(PoisonError::into_inner);
        let mut totals = TOTALS[self.label.index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        totals.capacity -= self.capacity as u128;
        if let Some(gauges) = last {
            gauges.publish(*totals);
        }
    }
}

/// Inert until the first polled admission. Shared by all bulkhead clones.
pub(crate) struct BulkheadMetrics {
    name: &'static str,
    capacity: usize,
    registration: OnceLock<Arc<Registration>>,
}

impl std::fmt::Debug for BulkheadMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BulkheadMetrics")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl BulkheadMetrics {
    pub(crate) fn new(name: &'static str, capacity: usize) -> Self {
        Self {
            name,
            capacity,
            registration: OnceLock::new(),
        }
    }

    pub(crate) fn observe(&self) -> BulkheadObservation {
        let registration = self
            .registration
            .get_or_init(|| {
                let label = NAMES.label(self.name);
                let registration = Arc::new(Registration {
                    label,
                    capacity: self.capacity,
                    last: Mutex::new(None),
                });
                TOTALS[label.index]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .capacity += self.capacity as u128;
                registration
            })
            .clone();
        // Refresh on every call: first use before recorder installation must
        // not permanently bind this bulkhead to the no-op recorder.
        let gauges = Gauges::new(registration.label);
        *registration
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(gauges.clone());
        let observation = BulkheadObservation {
            registration,
            gauges,
        };
        observation.update(|_| {});
        observation
    }
}

#[derive(Clone)]
pub(crate) struct BulkheadObservation {
    registration: Arc<Registration>,
    gauges: Gauges,
}

impl BulkheadObservation {
    fn update(&self, update: impl FnOnce(&mut Totals)) {
        let mut totals = TOTALS[self.registration.label.index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        update(&mut totals);
        // Serialize publication with integer updates, outside all admission
        // locks. A later snapshot can never be overwritten by an older one.
        self.gauges.publish(*totals);
    }

    pub(crate) fn waiting(&self) -> BulkheadWait {
        self.update(|totals| totals.waiters += 1);
        BulkheadWait {
            observation: self.clone(),
            started: Instant::now(),
        }
    }

    pub(crate) fn occupied(&self) -> BulkheadOccupied {
        self.update(|totals| totals.occupied += 1);
        BulkheadOccupied(self.clone())
    }
}

pub(crate) struct BulkheadWait {
    observation: BulkheadObservation,
    started: Instant,
}

impl Drop for BulkheadWait {
    fn drop(&mut self) {
        self.observation.update(|totals| totals.waiters -= 1);
        self.observation
            .gauges
            .wait
            .record(self.started.elapsed().as_secs_f64());
    }
}

pub(crate) struct BulkheadOccupied(BulkheadObservation);

impl Drop for BulkheadOccupied {
    fn drop(&mut self) {
        self.0.update(|totals| totals.occupied -= 1);
    }
}

pub(super) fn decision(name: &'static str, decision: &'static str) {
    let label = NAMES.label(name);
    if let Some(index) = index_of(BULKHEAD_DECISIONS, decision) {
        increment(
            DECISIONS.key(
                label.index * BULKHEAD_DECISIONS.len() + index,
                [("bulkhead", label.text), ("decision", decision)],
            ),
            1,
        );
    }
}
