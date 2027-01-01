use crate::{
    ForwardedCompletion, HttpFailure, InProcessRefusal, RequestInterruptionResponder,
    render_infrastructure_failure,
};
use axum::{
    Router,
    body::Body,
    extract::{
        FromRequestParts, MatchedPath, NestedPath, OriginalUri, RawPathParams, Request,
        rejection::RawPathParamsRejection,
    },
    http::request::Parts,
    response::Response,
};
use tower::ServiceExt;

/// In-process transport over a caller-composed [`Router`], prepared once and polled in the
/// caller's task. Unlike [`InProcessClient`](crate::InProcessClient), it proves no router layers;
/// [`request`](Self::request) rejects non-arrival requests with [`InProcessRefusal`].
///
/// ```compile_fail,E0277
/// fn cannot_claim_the_protected_client(
///     client: batter_axum::low_level::RouterClient,
/// ) -> batter_axum::InProcessClient {
///     client.into()
/// }
/// ```
///
/// ```compile_fail,E0277
/// async fn cannot_serve(
///     listener: tokio::net::TcpListener,
///     client: batter_axum::low_level::RouterClient,
/// ) {
///     axum::serve(listener, client).await.unwrap();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn requires_a_request_service<S: tower::Service<axum::extract::Request>>() {}
///
/// fn cannot_be_a_request_service() {
///     requires_a_request_service::<batter_axum::low_level::RouterClient>();
/// }
/// ```
///
/// ```compile_fail,E0616
/// fn cannot_read_the_prepared_field(client: batter_axum::low_level::RouterClient) {
///     let _ = client.prepared;
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn cannot_take_the_router(client: batter_axum::low_level::RouterClient) {
///     let _ = client.into_router();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn converts_into_a_router<T: Into<axum::Router>>() {}
///
/// fn cannot_convert_into_a_router() {
///     converts_into_a_router::<batter_axum::low_level::RouterClient>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn borrows_a_router<T: AsRef<axum::Router>>() {}
///
/// fn cannot_borrow_a_router() {
///     borrows_a_router::<batter_axum::low_level::RouterClient>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn dereferences_to_a_router<T: std::ops::Deref<Target = axum::Router>>() {}
///
/// fn cannot_dereference_to_a_router() {
///     dereferences_to_a_router::<batter_axum::low_level::RouterClient>();
/// }
/// ```
///
/// ```
/// use axum::{
///     Router,
///     body::Body,
///     extract::{OriginalUri, Request},
///     http::{StatusCode, Uri},
///     routing::get,
/// };
/// use batter_axum::{InProcessRefusal, low_level::RouterClient};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let client = RouterClient::new(Router::new().route("/work", get(|| async { "ok" })));
///
/// let fresh = Request::builder().uri("/work").body(Body::empty())?;
/// let served = client.request(fresh).await;
/// assert_eq!(served.status(), StatusCode::OK);
/// assert!(served.extensions().get::<InProcessRefusal>().is_none());
///
/// let mut reused = Request::builder().uri("/work").body(Body::empty())?;
/// reused
///     .extensions_mut()
///     .insert(OriginalUri(Uri::from_static("/earlier")));
/// let refused = client.request(reused).await;
/// assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
/// assert!(refused.extensions().get::<InProcessRefusal>().is_some());
/// # Ok(()) }
/// ```
#[derive(Clone)]
#[must_use = "issue requests through the client"]
pub struct RouterClient {
    prepared: Router,
}

impl RouterClient {
    /// Prepare `router` once at construction (matching Axum `into_make_service` via
    /// `Router::with_state(())`) and clone the prepared router per request.
    pub fn new(router: Router) -> Self {
        Self {
            prepared: router.with_state(()),
        }
    }

    /// Dispatches one fresh request through the router. Axum routing records, private Batter
    /// records and admission interruption responders trigger [`InProcessRefusal`] before routing.
    /// Build a new request and copy application extensions individually.
    pub async fn request(&self, request: Request<Body>) -> Response {
        let (mut parts, body) = request.into_parts();
        // A cloned extension map carries an empty slot. With the responder
        // removed, a caller-supplied OperationContext alone remains valid.
        if let Some(ForwardedCompletion::Detached) = parts.extensions.get() {
            parts.extensions.remove::<ForwardedCompletion>();
        }
        if carries_routing_record(&mut parts).await
            || crate::correlation::carries_private_record(&parts.extensions)
            || carries_admission_responder(&parts.extensions)
        {
            return refuse_at_entry();
        }
        let request = Request::from_parts(parts, body);
        match self.prepared.clone().oneshot(request).await {
            Ok(mut response) => {
                // The marker is `Copy`, so application code can put one it
                // read from an earlier refusal on the response it returns.
                // Only the refusal above may leave this method carrying it.
                response.extensions_mut().remove::<InProcessRefusal>();
                response
            }
            Err(never) => match never {},
        }
    }
}

fn carries_admission_responder(extensions: &axum::http::Extensions) -> bool {
    extensions.get::<RequestInterruptionResponder>().is_some()
}

async fn carries_routing_record(parts: &mut Parts) -> bool {
    let extensions = &parts.extensions;
    if extensions.get::<MatchedPath>().is_some()
        || extensions.get::<NestedPath>().is_some()
        || extensions.get::<OriginalUri>().is_some()
    {
        return true;
    }
    !matches!(
        RawPathParams::from_request_parts(parts, &()).await,
        Err(RawPathParamsRejection::MissingPathParams(_))
    )
}

fn refuse_at_entry() -> Response {
    tracing::error!(
        target: "batter",
        "in-process request refused: the request is not arrival-shaped"
    );
    let mut response = render_infrastructure_failure(HttpFailure::Internal, None);
    response.extensions_mut().insert(InProcessRefusal::new());
    response
}
