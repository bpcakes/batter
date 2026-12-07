use axum::{extract::MatchedPath, http::StatusCode};
use batter_core::telemetry::metrics::{
    INVALID_NAME, LABELS_COALESCED, OVERFLOW_NAME,
    catalog::http::*,
    facade::{self, Counter, Gauge, Histogram, Key, Label, Level, Metadata, SharedString},
};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::time::Instant;

static METADATA: Metadata<'static> = Metadata::new(module_path!(), Level::INFO, None);
static ROUTES: Mutex<Vec<Arc<Route>>> = Mutex::new(Vec::new());
static UNMATCHED: OnceLock<Arc<Route>> = OnceLock::new();
static INVALID: OnceLock<Arc<Route>> = OnceLock::new();
static OVERFLOW: OnceLock<Arc<Route>> = OnceLock::new();

struct Route {
    name: SharedString,
    active: Key,
    results: [Key; HTTP_RESULTS.len()],
    methods: [OnceLock<MethodKeys>; HTTP_METHODS.len()],
}

struct MethodKeys {
    duration: Key,
}

impl Route {
    fn new(name: &str) -> Self {
        let name = SharedString::from(name.to_owned());
        Self {
            results: std::array::from_fn(|index| {
                Key::from_parts(
                    HTTP_RESPONSE_CONSTRUCTIONS,
                    vec![
                        Label::new("route", name.clone()),
                        Label::from_static_parts("result", HTTP_RESULTS[index]),
                    ],
                )
            }),
            active: Key::from_parts(
                HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE,
                vec![Label::new("route", name.clone())],
            ),
            name,
            methods: [const { OnceLock::new() }; HTTP_METHODS.len()],
        }
    }

    fn method(&self, method: &'static str) -> &MethodKeys {
        let index = HTTP_METHODS
            .iter()
            .position(|value| *value == method)
            .unwrap_or(HTTP_METHODS.len() - 1);
        self.methods[index].get_or_init(|| {
            let labels = || {
                vec![
                    Label::from_static_parts("method", HTTP_METHODS[index]),
                    Label::new("route", self.name.clone()),
                ]
            };
            MethodKeys {
                duration: Key::from_parts(HTTP_RESPONSE_CONSTRUCTION_DURATION, labels()),
            }
        })
    }
}

fn coalesced(reason: &'static str) {
    facade::counter!(LABELS_COALESCED, "domain" => "http_route", "reason" => reason).increment(1);
}

fn route(path: Option<&MatchedPath>) -> Arc<Route> {
    let Some(path) = path else {
        return UNMATCHED
            .get_or_init(|| Arc::new(Route::new(HTTP_UNMATCHED_ROUTE)))
            .clone();
    };
    let name = path.as_str();
    if !valid_route_template(name) {
        coalesced("invalid");
        return INVALID
            .get_or_init(|| Arc::new(Route::new(INVALID_NAME)))
            .clone();
    }
    let mut routes = ROUTES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(route) = routes.iter().find(|route| route.name.as_ref() == name) {
        return route.clone();
    }
    if routes.len() < HTTP_ROUTE_CAPACITY {
        let route = Arc::new(Route::new(name));
        routes.push(route.clone());
        return route;
    }
    drop(routes);
    coalesced("capacity");
    OVERFLOW
        .get_or_init(|| Arc::new(Route::new(OVERFLOW_NAME)))
        .clone()
}

struct Measurement {
    results: [Counter; HTTP_RESULTS.len()],
    duration: Histogram,
    active: Gauge,
    started: Instant,
}

impl Measurement {
    fn finish(self, result: usize) {
        self.results[result].increment(1);
        self.duration.record(self.started.elapsed().as_secs_f64());
    }
}

impl Drop for Measurement {
    fn drop(&mut self) {
        self.active.decrement(1);
    }
}

/// The pending measurement is consumed by a response or by destruction.
/// Only the outer observer constructs this value; no paired API is exposed.
pub(in crate::observation) struct Observation(Option<Measurement>);

impl Observation {
    pub(in crate::observation) fn new(method: &'static str, path: Option<&MatchedPath>) -> Self {
        let route = route(path);
        let keys = route.method(method);
        let measurement = facade::with_recorder(|recorder| Measurement {
            results: std::array::from_fn(|index| {
                recorder.register_counter(&route.results[index], &METADATA)
            }),
            duration: recorder.register_histogram(&keys.duration, &METADATA),
            active: recorder.register_gauge(&route.active, &METADATA),
            started: Instant::now(),
        });
        measurement.active.increment(1);
        Self(Some(measurement))
    }

    pub(in crate::observation) fn responded(mut self, status: StatusCode) {
        let result = match status.as_u16() / 100 {
            1 => 0,
            2 => 1,
            3 => 2,
            4 => 3,
            5 => 4,
            _ => 5,
        };
        if let Some(measurement) = self.0.take() {
            measurement.finish(result);
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        if let Some(measurement) = self.0.take() {
            measurement.finish(if std::thread::panicking() { 7 } else { 6 });
        }
    }
}
