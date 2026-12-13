use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    response::Response,
};
use batter_axum::low_level::RouterClient;
use std::net::SocketAddr;

/// In-process transport that keeps the router private. [`Self::request`] refuses requests
/// carrying routing records, private adapter records or admission interruption responders.
///
/// ```compile_fail
/// async fn cannot_serve(listener: tokio::net::TcpListener, client: batter_runlimit::http::TestClient) {
///     axum::serve(listener, client).await.unwrap();
/// }
/// ```
///
/// ```compile_fail,E0308
/// fn cannot_claim_the_boundary_client(
///     client: batter_runlimit::http::TestClient,
/// ) -> batter_axum::InProcessClient {
///     client
/// }
/// ```
#[derive(Clone)]
pub struct TestClient {
    pub(super) client: RouterClient,
}

impl TestClient {
    /// Replaces any existing peer with the supplied synthetic peer. Routing records, private
    /// adapter records or admission interruption responders cause `batter_axum::InProcessRefusal`
    /// before authentication or quota checks.
    ///
    /// ```
    /// use axum::{body::Body, extract::Request, http::Extensions};
    ///
    /// #[derive(Clone)]
    /// struct Label(&'static str);
    ///
    /// fn redispatch(earlier: &Extensions) -> Request<Body> {
    ///     let mut request = Request::builder()
    ///         .method("POST")
    ///         .uri("/work")
    ///         .body(Body::empty())
    ///         .unwrap();
    ///     if let Some(label) = earlier.get::<Label>() {
    ///         request.extensions_mut().insert(label.clone());
    ///     }
    ///     request
    /// }
    /// # let _ = redispatch(&Extensions::new());
    /// ```
    pub async fn request(&self, mut request: Request<Body>, peer: SocketAddr) -> Response {
        request.extensions_mut().insert(ConnectInfo(peer));
        self.client.request(request).await
    }
}
