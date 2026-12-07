use super::{AssembledHttp, ProbePath, ProbeRegistrationError, probe::Probes};
use crate::{
    ReadinessDecision, ReadinessPolicy, browser::PrivateResponsePolicy, low_level::operational_http,
};
use axum::{http::request::Parts, middleware, response::Response};

/// HTTP composition for a probes-only server with no guarded routes, request budget, or
/// admission gate. Unmatched paths answer `404` in every lifecycle phase; requires at least
/// one [`ProbePath`] so [`Self::assemble`] is infallible.
///
/// ```no_run
/// use batter_axum::{ProbeBoundary, ProbePath, ReadinessPolicy};
/// use batter_core::startup::{ApplicationError, Startup};
/// # async fn worker(
/// #     supervisor: batter_core::lifecycle::Supervisor,
/// #     context: batter_core::operation::OperationContext,
/// #     cleanup: batter_core::cleanup::CleanupBudget,
/// #     address: std::net::SocketAddr,
/// # ) -> Result<(), batter_core::BoxError> {
/// let readiness = ReadinessPolicy::lifecycle_only(supervisor.handle().status());
/// let starting = Startup::protected(supervisor, context, cleanup, async move |scope| {
///     let listener = tokio::net::TcpListener::bind(address).await?;
///     ProbeBoundary::readiness(ProbePath::new("/health/ready")?, readiness)
///         .assemble()
///         .register_in(scope, "health-http", listener)?;
///     Ok::<(), ApplicationError>(())
/// })
/// .start();
/// let running = starting.finish().await?;
/// running.wait_checked().await?;
/// # Ok(()) }
/// ```
///
/// ```
/// use axum::{
///     Json,
///     body::Body,
///     extract::Request,
///     http::StatusCode,
///     response::IntoResponse,
/// };
/// use batter_axum::{
///     CorrelationId, ProbeBoundary, ProbePath, ReadinessPolicy,
///     browser::PrivateResponsePolicy,
/// };
/// use batter_core::{
///     lifecycle::{Readiness, ShutdownHandle},
///     readiness::ReadinessCondition,
/// };
/// use serde::Serialize;
/// use std::sync::{
///     Arc,
///     atomic::{AtomicBool, Ordering},
/// };
///
/// #[derive(Serialize)]
/// struct CapabilitiesReport {
///     lifecycle: &'static str,
///     signing_lease_valid: bool,
///     request_id: Option<String>,
/// }
///
/// # tokio::runtime::Builder::new_current_thread().enable_time().build()?.block_on(async {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// let signing_lease = Arc::new(AtomicBool::new(false));
///
/// let readiness = ReadinessPolicy::lifecycle_only(control.status()).with_condition(
///     ReadinessCondition::new("signing-lease")?,
///     {
///         let signing_lease = signing_lease.clone();
///         move || signing_lease.load(Ordering::Acquire)
///     },
/// );
/// let status = control.status();
/// let lease_observer = signing_lease.clone();
/// let assembled = ProbeBoundary::readiness(ProbePath::new("/health/ready")?, readiness)
///     .with_rendered_liveness(ProbePath::new("/health/capabilities")?, move |parts| {
///         let lifecycle = match status.readiness() {
///             Readiness::Starting => "starting",
///             Readiness::Ready => "ready",
///             Readiness::Draining => "draining",
///             Readiness::Stopped => "stopped",
///         };
///         let request_id = parts.extensions.get::<CorrelationId>().map(ToString::to_string);
///         Json(CapabilitiesReport {
///             lifecycle,
///             signing_lease_valid: lease_observer.load(Ordering::Acquire),
///             request_id,
///         })
///         .into_response()
///     })?
///     .with_response_policy(PrivateResponsePolicy::NoReferrer)
///     .assemble();
/// let client = assembled.in_process();
///
/// // While Starting: readiness is 503, capabilities is 200, unmatched is 404,
/// // and every response carries private-response headers and generated correlation.
/// let ready = client.request(Request::get("/health/ready").body(Body::empty())?).await;
/// assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
/// assert_eq!(ready.headers()["referrer-policy"], "no-referrer");
/// assert!(ready.headers().contains_key("x-request-id"));
///
/// let capabilities = client
///     .request(Request::get("/health/capabilities").body(Body::empty())?)
///     .await;
/// assert_eq!(capabilities.status(), StatusCode::OK);
/// assert_eq!(capabilities.headers()["cache-control"], "no-store");
///
/// let missing = client.request(Request::get("/missing").body(Body::empty())?).await;
/// assert_eq!(missing.status(), StatusCode::NOT_FOUND);
/// assert_eq!(missing.headers()["referrer-policy"], "no-referrer");
///
/// approval.approve();
/// signing_lease.store(true, Ordering::Release);
/// let ready = client.request(Request::get("/health/ready").body(Body::empty())?).await;
/// assert_eq!(ready.status(), StatusCode::OK);
///
/// control.request();
/// let ready = client.request(Request::get("/health/ready").body(Body::empty())?).await;
/// assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
/// let capabilities = client
///     .request(Request::get("/health/capabilities").body(Body::empty())?)
///     .await;
/// assert_eq!(capabilities.status(), StatusCode::OK);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// # })?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// ```compile_fail,E0599
/// let empty = batter_axum::ProbeBoundary::new();
/// ```
///
/// ```compile_fail,E0599
/// let empty = batter_axum::ProbeBoundary::default();
/// ```
///
/// ```compile_fail,E0599
/// use batter_axum::{ProbeBoundary, RouteGroup};
///
/// fn cannot_add_group(boundary: ProbeBoundary, group: RouteGroup) {
///     let _ = boundary.with_group(group);
/// }
/// ```
///
/// ```compile_fail,E0061
/// use batter_axum::{GuardedRouter, ProbeBoundary};
///
/// fn cannot_assemble_guarded(boundary: ProbeBoundary) {
///     let _ = boundary.assemble(GuardedRouter::new());
/// }
/// ```
///
/// ```compile_fail,E0308
/// use batter_axum::ProbeBoundary;
///
/// let _ = ProbeBoundary::liveness("/{*path}");
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_axum::{ProbeBoundary, browser::PrivateResponsePolicy};
///
/// fn discarded(boundary: ProbeBoundary) {
///     boundary.with_response_policy(PrivateResponsePolicy::NoReferrer);
/// }
/// ```
#[must_use = "assemble the probe boundary and register it"]
pub struct ProbeBoundary {
    probes: Probes,
}

impl ProbeBoundary {
    /// Start a probes-only boundary with an empty-body liveness probe at a
    /// validated literal path, answering `200`.
    pub fn liveness(path: ProbePath) -> Self {
        Self {
            probes: Probes::liveness(path),
        }
    }

    /// Start a probes-only boundary with an always-`200` synchronous probe at `path`.
    /// Follows [`HttpBoundary::with_rendered_liveness`](super::HttpBoundary::with_rendered_liveness):
    /// `render` receives metadata only, must not block, and stays at `INFO` severity.
    pub fn rendered_liveness<F>(path: ProbePath, render: F) -> Self
    where
        F: Fn(&Parts) -> Response + Send + Sync + 'static,
    {
        Self {
            probes: Probes::rendered_liveness(path, render),
        }
    }

    /// Start a probes-only boundary with an empty-body readiness probe at a
    /// validated literal path, answering `200` or `503` from `policy`.
    pub fn readiness<E: Send + Sync + 'static>(
        path: ProbePath,
        policy: ReadinessPolicy<E>,
    ) -> Self {
        Self {
            probes: Probes::readiness(path, policy),
        }
    }

    /// Start a probes-only boundary with a rendered readiness probe at `path`.
    /// Follows [`HttpBoundary::with_rendered_readiness`](super::HttpBoundary::with_rendered_readiness):
    /// `render` receives a [`ReadinessDecision`] and metadata, while `policy` owns status and level.
    pub fn rendered_readiness<E, F>(path: ProbePath, policy: ReadinessPolicy<E>, render: F) -> Self
    where
        E: Send + Sync + 'static,
        F: Fn(ReadinessDecision, &Parts) -> Response + Send + Sync + 'static,
    {
        Self {
            probes: Probes::rendered_readiness(path, policy, render),
        }
    }

    /// Apply `policy` headers (overwriting existing values) to every routed response—probes,
    /// `405`, and `404`. Does not cover pre-router server errors (e.g. Hyper `400`/`431`).
    pub fn with_response_policy(mut self, policy: PrivateResponsePolicy) -> Self {
        self.probes.set_policy(policy);
        self
    }

    /// Add an empty-body liveness probe at a distinct validated literal path.
    pub fn with_liveness(mut self, path: ProbePath) -> Result<Self, ProbeRegistrationError> {
        self.probes = self.probes.add_liveness(path)?;
        Ok(self)
    }

    /// Add an always-`200` synchronous rendered probe at a distinct `path`.
    /// See [`Self::rendered_liveness`] for the `render` contract.
    pub fn with_rendered_liveness<F>(
        mut self,
        path: ProbePath,
        render: F,
    ) -> Result<Self, ProbeRegistrationError>
    where
        F: Fn(&Parts) -> Response + Send + Sync + 'static,
    {
        self.probes = self.probes.add_rendered_liveness(path, render)?;
        Ok(self)
    }

    /// Add an empty-body readiness probe at a distinct validated literal path.
    pub fn with_readiness<E: Send + Sync + 'static>(
        mut self,
        path: ProbePath,
        policy: ReadinessPolicy<E>,
    ) -> Result<Self, ProbeRegistrationError> {
        self.probes = self.probes.add_readiness(path, policy)?;
        Ok(self)
    }

    /// Add a rendered readiness probe at a distinct `path`.
    /// See [`Self::rendered_readiness`] for the `render` contract.
    pub fn with_rendered_readiness<E, F>(
        mut self,
        path: ProbePath,
        policy: ReadinessPolicy<E>,
        render: F,
    ) -> Result<Self, ProbeRegistrationError>
    where
        E: Send + Sync + 'static,
        F: Fn(ReadinessDecision, &Parts) -> Response + Send + Sync + 'static,
    {
        self.probes = self.probes.add_rendered_readiness(path, policy, render)?;
        Ok(self)
    }

    /// Seal the probes-only boundary with correlation, HTTP observation, and optional
    /// private-response headers. Infallible because at least one validated probe is present.
    pub fn assemble(self) -> AssembledHttp {
        let router = self
            .probes
            .into_layered_router()
            .layer(middleware::from_fn(operational_http));
        AssembledHttp { router }
    }
}
