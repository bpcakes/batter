use std::sync::OnceLock;
use tracing_subscriber::{filter::LevelFilter, prelude::*};

pub fn new(subscriber: impl tracing::Subscriber + Send + Sync + 'static) -> tracing::Dispatch {
    // Keep the bootstrap maximum OFF until the real dispatch finishes rebuilding
    // interest with two registrations. NoSubscriber has no max-level hint and
    // would enable macros during the single-dispatch initialization window.
    static SENTINEL: OnceLock<tracing::Dispatch> = OnceLock::new();
    SENTINEL.get_or_init(|| {
        tracing::Dispatch::new(tracing_subscriber::registry().with(LevelFilter::OFF))
    });
    tracing::Dispatch::new(subscriber)
}
