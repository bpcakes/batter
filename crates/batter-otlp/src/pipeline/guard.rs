use crate::diagnostics::GuardRejections;
use batter_core::telemetry::metrics::{
    self as catalog,
    facade::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit},
};
#[cfg(test)]
use std::sync::RwLockWriteGuard;
use std::{
    collections::HashSet,
    sync::{
        Condvar, Mutex, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) const DESCRIPTION_MAX_BYTES: usize = 128;
pub(crate) const KEY_CAPACITY: usize = catalog::MAX_SERIES;

pub(crate) use batter_core::telemetry::metrics::catalog::HISTOGRAMS;
use batter_core::telemetry::metrics::catalog::{MetricKind as Kind, shape};

#[derive(Default)]
pub(crate) struct GuardState {
    keys: RwLock<HashSet<Key>>,
    gate: Mutex<Gate>,
    idle: Condvar,
    unknown_names: AtomicU64,
    invalid_labels: AtomicU64,
    invalid_descriptions: AtomicU64,
    unsupported_kinds: AtomicU64,
    capacity: AtomicU64,
}

#[derive(Default)]
struct Gate {
    closed: bool,
    active: usize,
}

struct InFlight<'a>(&'a GuardState);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut gate = self.0.gate.lock().unwrap_or_else(PoisonError::into_inner);
        gate.active -= 1;
        if gate.active == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl GuardState {
    pub(crate) fn rejections(&self) -> GuardRejections {
        GuardRejections {
            unknown_names: self.unknown_names.load(Ordering::Relaxed),
            invalid_labels: self.invalid_labels.load(Ordering::Relaxed),
            invalid_descriptions: self.invalid_descriptions.load(Ordering::Relaxed),
            unsupported_kinds: self.unsupported_kinds.load(Ordering::Relaxed),
            capacity: self.capacity.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub(crate) fn admitted(&self) -> usize {
        self.keys
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    pub(crate) fn hold_keys(&self) -> RwLockWriteGuard<'_, HashSet<Key>> {
        self.keys.write().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn gate_state(&self) -> (bool, usize) {
        let gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        (gate.closed, gate.active)
    }

    pub(crate) fn close(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        gate.closed = true;
        while gate.active != 0 {
            gate = self.idle.wait(gate).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn open(&self) -> Option<InFlight<'_>> {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if gate.closed {
            return None;
        }
        gate.active += 1;
        Some(InFlight(self))
    }

    fn reject(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn admit(&self, key: &Key, kind: Kind) -> bool {
        let Some(shape) = shape(key.name()) else {
            Self::reject(&self.unknown_names);
            return false;
        };
        if shape.kind() != kind {
            Self::reject(&self.unsupported_kinds);
            return false;
        }
        if !shape.accepts(key) {
            Self::reject(&self.invalid_labels);
            return false;
        }
        if self
            .keys
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(key)
        {
            return true;
        }
        let mut keys = self.keys.write().unwrap_or_else(PoisonError::into_inner);
        if keys.contains(key) {
            return true;
        }
        if keys.len() >= KEY_CAPACITY {
            drop(keys);
            Self::reject(&self.capacity);
            return false;
        }
        keys.insert(key.clone());
        true
    }

    fn describe(&self, name: &KeyName, kind: Kind, unit: Option<Unit>, text: &str) -> bool {
        let Some(shape) = shape(name.as_str()) else {
            Self::reject(&self.unknown_names);
            return false;
        };
        if shape.kind() != kind
            || unit != Some(shape.unit())
            || text.len() > DESCRIPTION_MAX_BYTES
            || text != shape.description()
        {
            Self::reject(&self.invalid_descriptions);
            return false;
        }
        true
    }
}

pub(crate) struct CatalogRecorder<R> {
    inner: R,
    state: std::sync::Arc<GuardState>,
}

impl<R: Recorder> CatalogRecorder<R> {
    pub(crate) fn new(inner: R, state: std::sync::Arc<GuardState>) -> Self {
        Self { inner, state }
    }

    #[cfg(test)]
    pub(crate) fn inner(&self) -> &R {
        &self.inner
    }
}

impl<R: Recorder> Recorder for CatalogRecorder<R> {
    fn describe_counter(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        let Some(_open) = self.state.open() else {
            return;
        };
        if self.state.describe(&key, Kind::Counter, unit, &description) {
            self.inner.describe_counter(key, unit, description);
        }
    }

    fn describe_gauge(&self, key: KeyName, _: Option<Unit>, _: SharedString) {
        let Some(_open) = self.state.open() else {
            return;
        };
        if shape(key.as_str()).is_some() {
            GuardState::reject(&self.state.invalid_descriptions);
        } else {
            GuardState::reject(&self.state.unknown_names);
        }
    }

    fn describe_histogram(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        let Some(_open) = self.state.open() else {
            return;
        };
        if self
            .state
            .describe(&key, Kind::Histogram, unit, &description)
        {
            self.inner.describe_histogram(key, unit, description);
        }
    }

    fn register_counter(&self, key: &Key, metadata: &Metadata<'_>) -> Counter {
        let Some(_open) = self.state.open() else {
            return Counter::noop();
        };
        if self.state.admit(key, Kind::Counter) {
            self.inner.register_counter(key, metadata)
        } else {
            Counter::noop()
        }
    }

    fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
        let Some(_open) = self.state.open() else {
            return Gauge::noop();
        };
        if shape(key.name()).is_some() {
            GuardState::reject(&self.state.unsupported_kinds);
        } else {
            GuardState::reject(&self.state.unknown_names);
        }
        Gauge::noop()
    }

    fn register_histogram(&self, key: &Key, metadata: &Metadata<'_>) -> Histogram {
        let Some(_open) = self.state.open() else {
            return Histogram::noop();
        };
        if self.state.admit(key, Kind::Histogram) {
            self.inner.register_histogram(key, metadata)
        } else {
            Histogram::noop()
        }
    }
}
