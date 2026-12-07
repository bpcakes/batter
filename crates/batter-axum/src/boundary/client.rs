use crate::low_level::RouterClient;
use axum::{body::Body, extract::Request, response::Response};
#[cfg(doc)]
use {
    crate::{HttpFailure, render_infrastructure_failure},
    axum::extract::{MatchedPath, NestedPath, OriginalUri, RawPathParams},
};

/// In-process transport from [`AssembledHttp::in_process`](super::AssembledHttp::in_process)
/// that runs requests through the full boundary without a listener, peer, or streaming.
/// Refuses Axum routing or Batter private records with [`InProcessRefusal`].
///
/// ```compile_fail,E0308
/// fn cannot_become_a_router(client: batter_axum::InProcessClient) -> axum::Router {
///     client
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn cannot_take_the_router(client: batter_axum::InProcessClient) {
///     let _ = client.into_router();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn converts_into_a_router<T: Into<axum::Router>>() {}
///
/// fn cannot_convert_into_a_router() {
///     converts_into_a_router::<batter_axum::InProcessClient>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn borrows_a_router<T: AsRef<axum::Router>>() {}
///
/// fn cannot_borrow_a_router() {
///     borrows_a_router::<batter_axum::InProcessClient>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn dereferences_to_a_router<T: std::ops::Deref<Target = axum::Router>>() {}
///
/// fn cannot_dereference_to_a_router() {
///     dereferences_to_a_router::<batter_axum::InProcessClient>();
/// }
/// ```
///
/// ```compile_fail,E0616
/// fn cannot_read_the_prepared_field(client: batter_axum::InProcessClient) {
///     let _ = client.prepared;
/// }
/// ```
///
/// ```compile_fail,E0277
/// async fn cannot_serve(listener: tokio::net::TcpListener, client: batter_axum::InProcessClient) {
///     axum::serve(listener, client).await.unwrap();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn requires_a_request_service<S: tower::Service<axum::extract::Request>>() {}
///
/// fn cannot_be_a_request_service() {
///     requires_a_request_service::<batter_axum::InProcessClient>();
/// }
/// ```
///
/// ```compile_fail,E0599
/// use axum::routing::get;
///
/// fn cannot_add_a_route(client: batter_axum::InProcessClient) {
///     let _ = client.route("/late", get(|| async { "outside" }));
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn cannot_add_a_layer(client: batter_axum::InProcessClient) {
///     let _ = client.layer(axum::middleware::from_fn(
///         |request: axum::extract::Request, next: axum::middleware::Next| async move {
///             next.run(request).await
///         },
///     ));
/// }
/// ```
#[derive(Clone)]
#[must_use = "issue requests through the client"]
pub struct InProcessClient {
    prepared: RouterClient,
}

impl InProcessClient {
    pub(super) fn new(router: axum::Router) -> Self {
        Self {
            prepared: RouterClient::new(router),
        }
    }

    /// Dispatch one arrival-shaped request through the prepared router in the caller's task.
    /// Requests carrying Axum routing or Batter private records are refused unrouted with a
    /// sanitized internal failure marked by [`InProcessRefusal`]; copy extensions individually.
    ///
    /// ```
    /// use axum::{body::Body, extract::Request, http::Extensions};
    ///
    /// #[derive(Clone)]
    /// struct Label(&'static str);
    ///
    /// fn redispatch(earlier: &Extensions) -> Request<Body> {
    ///     let mut request = Request::builder().uri("/view/9").body(Body::empty()).unwrap();
    ///     if let Some(label) = earlier.get::<Label>() {
    ///         request.extensions_mut().insert(label.clone());
    ///     }
    ///     request
    /// }
    /// # let _ = redispatch(&Extensions::new());
    /// ```
    ///
    /// ```
    /// use axum::{body::Body, extract::Request};
    ///
    /// #[derive(Clone)]
    /// struct Label(&'static str);
    ///
    /// fn rebuild(arrival: Request<Body>) -> Request<Body> {
    ///     let (parts, body) = arrival.into_parts();
    ///     let mut request = Request::builder()
    ///         .method(parts.method)
    ///         .version(parts.version)
    ///         .uri(parts.uri)
    ///         .body(body)
    ///         .unwrap();
    ///     *request.headers_mut() = parts.headers;
    ///     if let Some(label) = parts.extensions.get::<Label>() {
    ///         request.extensions_mut().insert(label.clone());
    ///     }
    ///     request
    /// }
    /// # let _ = rebuild(Request::new(Body::empty()));
    /// ```
    pub async fn request(&self, request: Request<Body>) -> Response {
        self.prepared.request(request).await
    }
}

/// Response extension marking a request refused at entry by [`InProcessClient::request`]
/// (or [`RouterClient::request`]) because it carried Axum routing or Batter private records.
/// Stripped from dispatched responses so its presence means this call refused unrouted.
///
/// ```
/// use axum::{
///     body::Body,
///     extract::{OriginalUri, Request},
///     http::{StatusCode, Uri},
///     routing::get,
/// };
/// use batter_axum::{
///     GuardedRouter, HttpBoundary, InProcessRefusal, RequestPolicy, ResponseConstructionBudget,
/// };
/// use batter_core::lifecycle::ShutdownHandle;
/// use std::time::Duration;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let budget = ResponseConstructionBudget::new(Duration::from_secs(1))?;
/// let client = HttpBoundary::new(RequestPolicy::new(control.operation_admission(), budget))
///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
///     .await?
///     .in_process();
///
/// // A routing record, here inserted by hand: refused before any route runs.
/// let mut reused = Request::builder().uri("/work").body(Body::empty())?;
/// reused
///     .extensions_mut()
///     .insert(OriginalUri(Uri::from_static("/earlier")));
/// let refused = client.request(reused).await;
/// assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
/// assert!(refused.extensions().get::<InProcessRefusal>().is_some());
///
/// // A response the boundary builds never carries it.
/// let fresh = Request::builder().uri("/work").body(Body::empty())?;
/// let served = client.request(fresh).await;
/// assert_eq!(served.status(), StatusCode::OK);
/// assert!(served.extensions().get::<InProcessRefusal>().is_none());
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0451
/// fn forge() -> batter_axum::InProcessRefusal {
///     batter_axum::InProcessRefusal { _private: () }
/// }
/// ```
///
/// ```compile_fail,E0624
/// fn forge() -> batter_axum::InProcessRefusal {
///     batter_axum::InProcessRefusal::new()
/// }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct InProcessRefusal {
    _private: (),
}

impl InProcessRefusal {
    pub(crate) const fn new() -> Self {
        Self { _private: () }
    }
}
