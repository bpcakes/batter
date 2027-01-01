use super::InProcessClient;
use crate::serving;
use axum::{Router, serve::Listener};
use batter_core::{RegistrationError, registration::RegistrationTarget};
use std::fmt;

/// A router sealed with the HTTP boundary so no route or layer can be added outside it.
/// Must be registered for serving or consumed into an [`InProcessClient`].
///
/// ```compile_fail,E0308
/// fn serve(assembled: batter_axum::AssembledHttp) -> axum::Router {
///     assembled
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn converts_into_a_router<T: Into<axum::Router>>() {}
///
/// fn cannot_convert_into_a_router() {
///     converts_into_a_router::<batter_axum::AssembledHttp>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn borrows_a_router<T: AsRef<axum::Router>>() {}
///
/// fn cannot_borrow_a_router() {
///     borrows_a_router::<batter_axum::AssembledHttp>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn dereferences_to_a_router<T: std::ops::Deref<Target = axum::Router>>() {}
///
/// fn cannot_dereference_to_a_router() {
///     dereferences_to_a_router::<batter_axum::AssembledHttp>();
/// }
/// ```
///
/// ```compile_fail,E0616
/// fn cannot_read_the_router_field(assembled: batter_axum::AssembledHttp) {
///     let _ = assembled.router;
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn cannot_take_the_router(assembled: batter_axum::AssembledHttp) {
///     let _ = assembled.into_router();
/// }
/// ```
///
/// ```compile_fail,E0599
/// use axum::routing::get;
///
/// fn cannot_append_a_late_route(assembled: batter_axum::AssembledHttp) {
///     let _ = assembled.route("/late", get(|| async { "outside the boundary" }));
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn cannot_wrap_the_assembly(assembled: batter_axum::AssembledHttp) {
///     let _ = assembled.layer(axum::middleware::from_fn(
///         |request: axum::extract::Request, next: axum::middleware::Next| async move {
///             next.run(request).await
///         },
///     ));
/// }
/// ```
///
/// ```compile_fail,E0277
/// async fn cannot_serve_directly(
///     listener: tokio::net::TcpListener,
///     assembled: batter_axum::AssembledHttp,
/// ) {
///     axum::serve(listener, assembled).await.unwrap();
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn requires_a_request_service<S: tower::Service<axum::extract::Request>>() {}
///
/// fn cannot_be_a_request_service() {
///     requires_a_request_service::<batter_axum::AssembledHttp>();
/// }
/// ```
#[must_use = "register the assembled boundary or consume it into a request client"]
pub struct AssembledHttp {
    pub(super) router: Router,
}

impl AssembledHttp {
    /// Registers the assembled server using `listener` (any [`axum::serve::Listener`], including
    /// TCP, Unix, or custom TLS listeners); see [`crate::low_level::register_http_in`].
    ///
    /// ```no_run
    /// use axum::serve::Listener;
    /// use batter_axum::AssembledHttp;
    /// use batter_core::registration::RegistrationTarget;
    /// use std::fmt::Debug;
    ///
    /// fn serve<T, L>(assembled: AssembledHttp, scope: &mut T, listener: L)
    ///     -> Result<(), batter_core::BoxError>
    /// where
    ///     T: RegistrationTarget + ?Sized,
    ///     L: Listener,
    ///     L::Addr: Debug,
    /// {
    ///     assembled.register_in::<T>(scope, "http", listener)?;
    ///     Ok(())
    /// }
    /// ```
    pub fn register_in<T: RegistrationTarget + ?Sized>(
        self,
        target: &mut T,
        name: &'static str,
        listener: impl Listener<Addr: fmt::Debug>,
    ) -> Result<(), RegistrationError> {
        serving::register_http_in(target, name, listener, self.router)
    }

    /// Registers the server exposing the listener's direct peer address (ignoring forwarded
    /// headers); see [`crate::low_level::register_http_with_connect_info_in`].
    pub fn register_with_connect_info_in<T: RegistrationTarget + ?Sized>(
        self,
        target: &mut T,
        name: &'static str,
        listener: impl Listener<Addr: Clone + fmt::Debug + Sync + 'static>,
    ) -> Result<(), RegistrationError> {
        serving::register_http_with_connect_info_in(target, name, listener, self.router)
    }

    /// Serve HTTP/1 with direct peer ConnectInfo; no HTTP/2, and upgrade offers get 501 on any path.
    /// On notice or drain, send accepted answers whole, take a request only while idle and close,
    /// even with an upload open. Answers produced while retiring (refusals too) are marked for close.
    pub fn register_http1_with_connect_info_in<T: RegistrationTarget + ?Sized>(
        self,
        target: &mut T,
        name: &'static str,
        listener: impl Listener<Addr: Clone + fmt::Debug + Sync + 'static>,
        closing: serving::HttpClosing,
    ) -> Result<(), RegistrationError> {
        serving::closing::register(target.registration(), name, listener, self.router, closing)
    }

    /// Consumes the assembly into an opaque [`InProcessClient`] that dispatches requests through
    /// the boundary without a socket; proves response construction, not serving compatibility.
    ///
    /// ```
    /// use axum::{body::Body, extract::Request, http::StatusCode, routing::get};
    /// use batter_core::lifecycle::ShutdownHandle;
    /// use batter_axum::{
    ///     GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
    /// };
    /// use std::time::Duration;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    /// approval.approve();
    /// let budget = ResponseConstructionBudget::new(Duration::from_secs(1))?;
    /// let client = HttpBoundary::new(RequestPolicy::new(control.operation_admission(), budget))
    ///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
    ///     .await?
    ///     .in_process();
    /// let request = Request::builder().uri("/work").body(Body::empty())?;
    /// assert_eq!(client.request(request).await.status(), StatusCode::OK);
    /// # Ok(()) }
    /// ```
    pub fn in_process(self) -> InProcessClient {
        InProcessClient::new(self.router)
    }
}
