//! Output contract for adapter-owned synchronous renderers.

use crate::{RenderedInterruption, unwind};
use axum::{
    http::request::Parts,
    response::{IntoResponse, Response},
};
use std::{mem, panic::resume_unwind};

/// Request metadata retained by a custom renderer. The last shared owner
/// releases each independently accessible application value before resuming
/// a destructor panic. Extensions can only be released as a collection.
pub(crate) struct RendererParts(pub(crate) Parts);

impl Drop for RendererParts {
    fn drop(&mut self) {
        let mut failure = None;
        let uri = mem::take(&mut self.0.uri).into_parts();
        unwind::destroy(uri.scheme, &mut failure);
        unwind::destroy(uri.authority, &mut failure);
        unwind::destroy(uri.path_and_query, &mut failure);
        for (_, value) in self.0.headers.drain() {
            unwind::destroy(value, &mut failure);
        }
        unwind::destroy(mem::take(&mut self.0.extensions), &mut failure);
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
