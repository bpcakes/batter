use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    response::Response,
};
use batter_axum::low_level::RouterClient;
use std::net::SocketAddr;

/// Synthetic in-process test transport; does not implement `Service` or expose its `Router`.
/// [`Self::request`] accepts only arrival-shaped requests without routing or private records.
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
    /// Dispatches `request` with synthetic `peer`, replacing any existing peer.
    /// Refuses requests carrying Axum routing or adapter private records with
    /// `batter_axum::InProcessRefusal` before auth or quota admission.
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
