use bytes::Bytes;
use zeroize::Zeroize;

#[derive(Debug)]
pub(super) struct LimitExceeded;

// Box<[u8]> has no reserve/shrink that could return unwiped bytes to the
// allocator, making Drop the sole release path across growth and early returns.
pub(super) struct ZeroizingBuffer {
    storage: Box<[u8]>,
    filled: usize,
}

impl ZeroizingBuffer {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            storage: vec![0; capacity].into_boxed_slice(),
            filled: 0,
        }
    }

    pub(super) fn append(&mut self, chunk: &[u8], limit: usize) -> Result<(), LimitExceeded> {
        let needed = self.filled.saturating_add(chunk.len());
        if needed > limit {
            return Err(LimitExceeded);
        }
        if needed > self.storage.len() {
            let target = needed.max(self.storage.len().saturating_mul(2)).min(limit);
            let mut grown = Self::with_capacity(target);
            grown.storage[..self.filled].copy_from_slice(self.as_ref());
            grown.filled = self.filled;
            *self = grown;
        }
        self.storage[self.filled..needed].copy_from_slice(chunk);
        self.filled = needed;
        Ok(())
    }

    pub(super) fn into_bytes(self) -> Bytes {
        Bytes::from_owner(self)
    }
}

impl AsRef<[u8]> for ZeroizingBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.storage[..self.filled]
    }
}

impl Drop for ZeroizingBuffer {
    fn drop(&mut self) {
        #[cfg(test)]
        let held = self.as_ref().to_vec();
        self.storage.as_mut().zeroize();
        #[cfg(test)]
        probe::record(held, &self.storage);
    }
}

#[cfg(test)]
pub(super) mod probe;
#[cfg(test)]
mod tests;
