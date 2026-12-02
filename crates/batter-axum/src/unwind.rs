//! Destruction boundaries shared by owned response bodies and renderer metadata.

use std::panic::{AssertUnwindSafe, catch_unwind};

pub(crate) type Unwound = Box<dyn std::any::Any + Send>;

/// Install the owner’s subscriber when tracing permits it. Cancellation and
/// destruction still run if a callback already holds the dispatcher slot.
pub(crate) fn teardown_dispatch(
    under: &tracing::Dispatch,
) -> Option<tracing::dispatcher::DefaultGuard> {
    // get_current distinguishes an ordinary empty dispatcher from a lookup
    // inside a borrowed callback. End the lookup before installing the guard.
    tracing_core::dispatcher::get_current(|_| ())?;
    Some(tracing::dispatcher::set_default(under))
}

/// Keep the latest unwind. Dispose of the earlier payload with its panic
/// caught too. If that disposal creates another opaque payload, releasing it
/// could recurse indefinitely or unwind into still-owned values. As in core
/// startup cleanup, retain that allocation without invoking its destructor.
pub(crate) fn destroy<T>(value: T, unwound: &mut Option<Unwound>) {
    if let Err(later) = catch_unwind(AssertUnwindSafe(|| drop(value)))
        && let Some(earlier) = unwound.replace(later)
    {
        discard_superseded(earlier);
    }
}

/// Release a separately owned value while the primary panic is caught.
pub(crate) fn discard_after_panic<T>(value: T) {
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        discard_superseded(secondary);
    }
}

pub(crate) fn discard_superseded(earlier: Unwound) {
    if let Err(disposal) = catch_unwind(AssertUnwindSafe(|| drop(earlier)))
        && !disposal.is::<String>()
        && !disposal.is::<&'static str>()
    {
        std::mem::forget(disposal);
    }
}
