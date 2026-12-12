use batter_core::telemetry::with_current_dispatch;
use std::{
    fmt,
    future::Future,
    sync::{Arc, Mutex, OnceLock},
};
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    metadata::LevelFilter,
    span::{Attributes, Id, Record},
};

struct OffSubscriber;

impl Subscriber for OffSubscriber {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::OFF)
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[derive(Clone, Default)]
struct QueryRecorder(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct QueryFields {
    summary: String,
    statement: String,
}

impl QueryFields {
    fn set(&mut self, name: &str, value: String) {
        match name {
            "summary" => self.summary = value,
            "db.statement" => self.statement = value,
            _ => {}
        }
    }
}

impl Visit for QueryFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.set(field.name(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.set(
            field.name(),
            format!("{value:?}").trim_matches('"').to_owned(),
        );
    }
}

impl Subscriber for QueryRecorder {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query"
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut fields = QueryFields::default();
        event.record(&mut fields);
        let sql = if fields.statement.trim().is_empty() {
            fields.summary.trim().to_owned()
        } else {
            fields.statement.trim().to_owned()
        };
        self.0.lock().expect("query recorder lock").push(sql);
    }
}

pub(crate) async fn record_queries<T>(future: impl Future<Output = T>) -> (T, Vec<String>) {
    // Keep two live registrations so tracing-core's single-dispatch cache
    // cannot pin sqlx::query callsites to Interest::never() across parallel tests.
    static SENTINEL: OnceLock<tracing::Dispatch> = OnceLock::new();
    SENTINEL.get_or_init(|| tracing::Dispatch::new(OffSubscriber));
    let recorder = QueryRecorder::default();
    let dispatch = tracing::Dispatch::new(recorder.clone());
    let future = tracing::dispatcher::with_default(&dispatch, || with_current_dispatch(future));
    let value = future.await;
    let recorded = recorder.0.lock().expect("query recorder lock").clone();
    (value, recorded)
}
