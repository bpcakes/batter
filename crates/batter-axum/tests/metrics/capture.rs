use batter_core::telemetry::metrics::{catalog, facade::*};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Default, Clone)]
pub struct Capture(Arc<Mutex<HashMap<Key, Vec<f64>>>>);

impl Capture {
    pub fn values(&self, name: &str, labels: &[(&str, &str)]) -> Vec<f64> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| {
                key.name() == name
                    && labels.iter().all(|(k, v)| {
                        key.labels()
                            .any(|label| label.key() == *k && label.value() == *v)
                    })
            })
            .flat_map(|(_, values)| values.clone())
            .collect()
    }
    pub fn keys(&self) -> Vec<Key> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
    fn handle(&self, key: &Key, kind: catalog::MetricKind) -> Arc<Handle> {
        let shape = catalog::shape(key.name()).unwrap();
        assert!(shape.kind() == kind);
        assert!(shape.accepts(key), "invalid key: {key:?}");
        Arc::new(Handle(self.clone(), key.clone()))
    }
}

struct Handle(Capture, Key);
impl CounterFn for Handle {
    fn increment(&self, value: u64) {
        self.0
            .0
            .lock()
            .unwrap()
            .entry(self.1.clone())
            .or_default()
            .push(value as f64);
    }
    fn absolute(&self, _: u64) {
        panic!("not used by HTTP instrumentation");
    }
}
impl GaugeFn for Handle {
    fn increment(&self, value: f64) {
        self.0
            .0
            .lock()
            .unwrap()
            .entry(self.1.clone())
            .or_default()
            .push(value);
    }
    fn decrement(&self, value: f64) {
        GaugeFn::increment(self, -value);
    }
    fn set(&self, _: f64) {
        panic!("not used by HTTP instrumentation");
    }
}
impl HistogramFn for Handle {
    fn record(&self, value: f64) {
        self.0
            .0
            .lock()
            .unwrap()
            .entry(self.1.clone())
            .or_default()
            .push(value);
    }
}
impl Recorder for Capture {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        Counter::from_arc(self.handle(key, catalog::MetricKind::Counter))
    }
    fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::from_arc(self.handle(key, catalog::MetricKind::Gauge))
    }
    fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::from_arc(self.handle(key, catalog::MetricKind::Histogram))
    }
}
