use std::{
    any::Any,
    fmt,
    sync::{Mutex, TryLockError},
};

/// Retained unwinding panic payload; default formatting never inspects or prints it.
pub struct PanicPayload(Mutex<Box<dyn Any + Send>>);

/// Transient contention error returned when another caller is already inspecting the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("panic payload is already being inspected")]
pub struct PanicPayloadBusy;

impl PanicPayload {
    pub(crate) fn new(payload: Box<dyn Any + Send>) -> Self {
        Self(Mutex::new(payload))
    }

    /// Non-blocking inspection of the retained payload in a short trusted callback.
    /// Returns [`PanicPayloadBusy`] on concurrent or recursive inspection (poison-tolerant).
    ///
    /// ```
    /// use batter_core::{PanicPayload, PanicPayloadBusy};
    ///
    /// fn is_string(payload: &PanicPayload) -> Result<bool, PanicPayloadBusy> {
    ///     payload.try_inspect(|value| value.is::<&'static str>())
    /// }
    /// ```
    pub fn try_inspect<T>(
        &self,
        inspect: impl FnOnce(&(dyn Any + Send)) -> T,
    ) -> Result<T, PanicPayloadBusy> {
        let payload = match self.0.try_lock() {
            Ok(payload) => payload,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(PanicPayloadBusy),
        };
        Ok(inspect(&**payload))
    }
}

impl fmt::Debug for PanicPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Preserve the established redacted diagnostic for compatibility.
        f.write_str("startup panic payload retained")
    }
}
