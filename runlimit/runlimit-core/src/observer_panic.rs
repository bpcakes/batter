use std::panic::{AssertUnwindSafe, catch_unwind};

// Forget opaque payloads so arbitrary Drop impls cannot unwind or block after mutation.
pub(crate) fn isolate(callback: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(callback))
        && !payload.is::<String>()
        && !payload.is::<&'static str>()
    {
        std::mem::forget(payload);
    }
}
