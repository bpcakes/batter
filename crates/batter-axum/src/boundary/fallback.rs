use super::{BoundaryAssemblyError, HttpBoundary};
use crate::{correlation, rendering::PolicyResponse};
use axum::{Router, extract::Request, http::request::Parts, response::Response};
use std::sync::Arc;

type Renderer = dyn Fn(&Parts) -> PolicyResponse + Send + Sync;

pub(super) struct RenderedFallback(Arc<Renderer>);

impl RenderedFallback {
    pub(super) fn into_router(self) -> Router {
        Router::new().fallback(move |request: Request| {
            let render = self.0.clone();
            async move {
                let (parts, body) = request.into_parts();
                drop(body);
                render(&correlation::renderer_parts(parts))
            }
        })
    }
}

impl HttpBoundary {
    /// Render unmatched paths outside admission, receiving request metadata (no body) and
    /// running synchronously without blocking or deadlines. Fails if a second renderer or a
    /// guarded fallback is configured; group policies do not apply.
    ///
    /// ```
    /// use axum::{http::StatusCode, response::IntoResponse, routing::get};
    /// use batter_axum::{GuardedRouter, HttpBoundary, RequestPolicy, browser::PrivateResponsePolicy};
    /// # async fn example(policy: RequestPolicy) -> Result<(), Box<dyn std::error::Error>> {
    /// let assembled = HttpBoundary::new(policy)
    ///     .with_rendered_fallback(|parts| {
    ///         let mut response = (StatusCode::NOT_FOUND, "not found").into_response();
    ///         if parts.uri.path().starts_with("/private/") {
    ///             PrivateResponsePolicy::NoReferrer.apply(response.headers_mut());
    ///         }
    ///         response
    ///     })?
    ///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
    ///     .await?;
    /// # let _ = assembled;
    /// # Ok(()) }
    /// ```
    pub fn with_rendered_fallback<F>(mut self, render: F) -> Result<Self, BoundaryAssemblyError>
    where
        F: Fn(&Parts) -> Response + Send + Sync + 'static,
    {
        if self.fallback.is_some() {
            return Err(BoundaryAssemblyError::ConflictingFallback);
        }
        self.fallback = Some(RenderedFallback(Arc::new(move |parts| {
            PolicyResponse::new(render(parts))
        })));
        Ok(self)
    }
}
