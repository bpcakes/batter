//! Hard-bounded, process-local fixed-window ([`MemoryStore`]) and GCRA ([`GcraStore`]) stores.
//! Neither store evicts live entries; checks fail closed on poisoned shards and support
//! atomic batches and bounded expiry cleanup.

pub mod attempts;
mod clock;
mod config;
mod errors;
mod gcra;
mod shards;
mod shell;
mod stats;
mod store;
#[cfg(test)]
mod test_support;

pub use clock::{Clock, SystemClock};
pub use config::{MemoryStoreConfig, MemoryStoreConfigError};
pub use errors::{MemoryBatchError, PoisonedShardError};
pub use gcra::{GcraBatchError, GcraCheckError, GcraStore, GcraStoreBuilder};
pub use stats::MemoryStoreStats;
pub use store::{MemoryStore, MemoryStoreBuilder};
