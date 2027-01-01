use std::panic::{AssertUnwindSafe, catch_unwind};

pub(crate) type Unwound = Box<dyn std::any::Any + Send>;

pub(crate) fn teardown_dispatch(
    under: &tracing::Dispatch,
) -> Option<tracing::dispatcher::DefaultGuard> {
    // get_current distinguishes an ordinary empty dispatcher from a lookup
    // inside a borrowed callback. End the lookup before installing the guard.
    tracing_core::dispatcher::get_current(|_| ())?;
    Some(tracing::dispatcher::set_default(under))
}

// Intentionally leak nested panic payloads during disposal to avoid infinite
// drop recursion or unwinding into still-owned values.
pub(crate) fn destroy<T>(value: T, unwound: &mut Option<Unwound>) {
    if let Err(later) = catch_unwind(AssertUnwindSafe(|| drop(value)))
        && let Some(earlier) = unwound.replace(later)
    {
        discard_superseded(earlier);
    }
}

pub(crate) fn isolate<T>(operation: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(result) => Some(result),
        Err(panic) => {
            discard_superseded(panic);
            None
        }
    }
}

pub(crate) fn discard_after_panic<T>(value: T) {
    isolate(|| drop(value));
}

pub(crate) fn discard_superseded(earlier: Unwound) {
    if let Err(disposal) = catch_unwind(AssertUnwindSafe(|| drop(earlier)))
        && !disposal.is::<String>()
        && !disposal.is::<&'static str>()
    {
        std::mem::forget(disposal);
    }
}
