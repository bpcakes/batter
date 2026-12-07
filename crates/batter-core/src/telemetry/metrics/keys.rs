use metrics::{Key, Label, Level, Metadata};
use std::sync::OnceLock;

static METADATA: Metadata<'static> =
    Metadata::new(module_path!(), Level::INFO, Some(module_path!()));

pub(super) struct KeyCache<const N: usize> {
    name: &'static str,
    keys: [OnceLock<Key>; N],
}

impl<const N: usize> KeyCache<N> {
    pub(super) const fn new(name: &'static str) -> Self {
        Self {
            name,
            keys: [const { OnceLock::new() }; N],
        }
    }

    pub(super) fn key<const L: usize>(
        &self,
        index: usize,
        labels: [(&'static str, &'static str); L],
    ) -> &Key {
        self.keys[index].get_or_init(|| {
            let labels = labels.map(|(key, value)| Label::from_static_parts(key, value));
            Key::from_parts(self.name, labels.to_vec())
        })
    }
}

// Return None instead of panicking on vocabulary mismatch: called from Drop.
pub(super) fn index_of(values: &[&str], value: &str) -> Option<usize> {
    values
        .iter()
        .position(|candidate| std::ptr::eq(*candidate, value) || *candidate == value)
}

pub(super) fn increment(key: &Key, by: u64) {
    metrics::with_recorder(|recorder| recorder.register_counter(key, &METADATA).increment(by));
}

pub(super) fn sample(key: &Key, value: f64) {
    metrics::with_recorder(|recorder| recorder.register_histogram(key, &METADATA).record(value));
}
