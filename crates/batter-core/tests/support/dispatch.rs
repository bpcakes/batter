use std::sync::OnceLock;
use tracing_subscriber::{filter::LevelFilter, prelude::*};

pub fn new(subscriber: impl tracing::Subscriber + Send + Sync + 'static) -> tracing::Dispatch {
    // Work around tracing-core 0.1.36's single-dispatch interest cache
    // (tokio-rs/tracing#2874) without installing a global default subscriber.
    // LevelFilter::OFF keeps max-level hints off during bootstrap; NoSubscriber has none.
    static SENTINEL: OnceLock<tracing::Dispatch> = OnceLock::new();
    SENTINEL.get_or_init(|| {
        tracing::Dispatch::new(tracing_subscriber::registry().with(LevelFilter::OFF))
    });
    tracing::Dispatch::new(subscriber)
}
