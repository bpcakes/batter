/// Current bounded-store usage.
///
/// With the `serde` feature, this serializes as an object containing `entries`,
/// `capacity`, and `shard_count`. Telemetry is intentionally serialize-only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename = "MemoryStoreStatsWire")
)]
pub struct MemoryStoreStats {
    entries: usize,
    capacity: usize,
    shard_count: usize,
}

impl MemoryStoreStats {
    pub(crate) const fn from_parts(entries: usize, capacity: usize, shard_count: usize) -> Self {
        Self {
            entries,
            capacity,
            shard_count,
        }
    }

    /// Returns the number of stored counters.
    pub const fn entries(self) -> usize {
        self.entries
    }

    /// Returns the hard maximum number of stored counters.
    pub const fn capacity(self) -> usize {
        self.capacity
    }

    /// Returns the number of independently locked shards.
    pub const fn shard_count(self) -> usize {
        self.shard_count
    }
}
