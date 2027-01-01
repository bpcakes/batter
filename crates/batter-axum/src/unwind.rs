use std::panic::{AssertUnwindSafe, catch_unwind};
use tracing::{
    Dispatch,
    dispatcher::{self, DefaultGuard},
};

pub(crate) type Unwound = Box<dyn std::any::Any + Send>;

pub(crate) fn registration_dispatch() -> Option<(Dispatch, DefaultGuard)> {
    let dispatch = tracing_core::dispatcher::get_current(Clone::clone)?;
    let guard = install_dispatch(&dispatch)?;
    Some((dispatch, guard))
}

pub(crate) fn teardown_dispatch(under: &Dispatch) -> Option<DefaultGuard> {
    tracing_core::dispatcher::get_current(|_| ())?;
    install_dispatch(under)
}

fn install_dispatch(under: &Dispatch) -> Option<DefaultGuard> {
    // If the last scope exits on another thread, get_current can read the global
    // dispatcher while get_default still borrows this thread's slot. Only a
    // successful installation guarantees we can switch dispatchers for teardown.
    match catch_unwind(AssertUnwindSafe(|| dispatcher::set_default(under))) {
        Ok(guard) => Some(guard),
        Err(panic) => {
            discard_superseded(panic);
            None
        }
    }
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

pub(crate) fn isolate(operation: impl FnOnce()) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(operation)) {
        discard_superseded(panic);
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
