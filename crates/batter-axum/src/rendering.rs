//! Output contract for adapter-owned synchronous renderers.

use crate::{RenderedInterruption, unwind};
use axum::{
    http::request::Parts,
    response::{IntoResponse, Response},
};
use std::{
    mem,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};
use tracing::dispatcher;

/// Request metadata retained by a custom renderer. The last shared owner
/// releases each independently accessible application value before resuming
/// a destructor panic. Extensions can only be released as a collection.
pub(crate) struct RendererParts {
    pub(crate) parts: Parts,
    dispatch: dispatcher::WeakDispatch,
}

impl RendererParts {
    pub(crate) fn new(parts: Parts) -> Self {
        Self {
            parts,
            dispatch: dispatcher::get_default(tracing::Dispatch::downgrade),
        }
    }
}

impl Drop for RendererParts {
    fn drop(&mut self) {
        // A responder clone can be the last owner on another task. A scoped
        // get_default callback can already borrow tracing's dispatcher slot.
        // If it prevents installation, still destroy each value independently.
        let _guard = self.dispatch.upgrade().and_then(|dispatch| {
            match catch_unwind(AssertUnwindSafe(|| dispatcher::set_default(&dispatch))) {
                Ok(guard) => Some(guard),
                Err(panic) => {
                    unwind::discard_superseded(panic);
                    None
                }
            }
        });
        let mut failure = None;
        let uri = mem::take(&mut self.parts.uri);
        // The consuming conversion can release an empty path's backing
        // storage before returning its parts. Keep the borrowed components
        // alive until the original URI has been destroyed under protection.
        let scheme = uri.scheme().cloned();
        let authority = uri.authority().cloned();
        let path = uri.path_and_query().cloned();
        unwind::destroy(uri, &mut failure);
        unwind::destroy(scheme, &mut failure);
        unwind::destroy(authority, &mut failure);
        unwind::destroy(path, &mut failure);
        for (_, value) in self.parts.headers.drain() {
            unwind::destroy(value, &mut failure);
        }
        unwind::destroy(mem::take(&mut self.parts.extensions), &mut failure);
        if let Some(panic) = failure {
            if std::thread::panicking() {
                unwind::discard_superseded(panic);
            } else {
                resume_unwind(panic);
            }
        }
    }
}

/// A rendered response without interruption evidence from a previous response.
///
/// Stored renderer callbacks return this opaque value, so their callers cannot
/// forget cleanup. Ordinary handler responses never pass through this type.
pub(crate) struct PolicyResponse(Response);

impl PolicyResponse {
    pub(crate) fn new(mut response: Response) -> Self {
        response.extensions_mut().remove::<RenderedInterruption>();
        Self(response)
    }
}

impl IntoResponse for PolicyResponse {
    fn into_response(self) -> Response {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        http::{Request, Uri, uri::PathAndQuery},
    };
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    #[test]
    fn a_uri_owner_panic_does_not_unwind_through_other_request_metadata() {
        struct Fragment;
        impl AsRef<[u8]> for Fragment {
            fn as_ref(&self) -> &[u8] {
                b"#fragment"
            }
        }
        impl Drop for Fragment {
            fn drop(&mut self) {
                panic!("fragment released");
            }
        }
        #[derive(Clone)]
        struct ObserveRelease(Arc<AtomicBool>);
        impl Drop for ObserveRelease {
            fn drop(&mut self) {
                self.0.store(!std::thread::panicking(), Ordering::SeqCst);
            }
        }

        let clean_release = Arc::new(AtomicBool::new(false));
        let path = PathAndQuery::from_maybe_shared(Bytes::from_owner(Fragment)).unwrap();
        let (mut parts, ()) = Request::new(()).into_parts();
        parts.uri = Uri::from(path);
        parts
            .extensions
            .insert(ObserveRelease(clean_release.clone()));
        let panic = catch_unwind(AssertUnwindSafe(|| drop(RendererParts::new(parts)))).unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"fragment released"));
        assert!(clean_release.load(Ordering::SeqCst));
    }
}
