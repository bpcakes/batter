//! Library-owned probes-only HTTP composition with no guarded route groups.

use super::{AssembledHttp, ProbePath, ProbeRegistrationError, probe::Probes};
use crate::{
    ReadinessDecision, ReadinessPolicy, browser::PrivateResponsePolicy, low_level::operational_http,
};
use axum::{http::request::Parts, middleware, response::Response};

/// Library-owned HTTP composition for a server that exposes only probes.
///
/// Use this for a background worker's health and diagnostics server that has no
/// guarded application routes. Unlike [`HttpBoundary`](super::HttpBoundary), it
/// accepts no [`RequestPolicy`](crate::RequestPolicy),
/// [`OperationAdmission`](batter_core::lifecycle::OperationAdmission),
/// [`ResponseConstructionBudget`](crate::ResponseConstructionBudget),
/// [`GuardedRouter`](super::GuardedRouter) or [`RouteGroup`](super::RouteGroup),
/// so a probes-only server never fabricates an unreachable request budget or
/// holds admission authority it never uses.
///
/// Every constructor requires the first validated literal [`ProbePath`], so an
/// empty probes-only boundary is unrepresentable and [`Self::assemble`] is
/// synchronous and infallible. The assembled router has one fixed shape: server
/// correlation and the single HTTP observer are outermost, followed by the
/// optional [`PrivateResponsePolicy`] around every response the router returns
/// (probe answers, `405` method rejections and `404` unmatched paths), with no
/// admission gate anywhere. Unmatched paths answer `404` in every lifecycle
/// phase rather than `503` while starting or draining. Assembly returns the
/// same sealed [`AssembledHttp`], consumed only into protected serving or an
/// opaque [`InProcessClient`](super::InProcessClient).
///
/// Always-200 synchronous diagnostics or capabilities reports sampled from
/// in-memory lifecycle or lease observers belong on [`Self::rendered_liveness`]
/// / [`Self::with_rendered_liveness`]: their contract is identical to rendered
/// liveness (outside admission, synchronous over `&Parts`, forced `200`,
/// default `INFO` completion). Any probe whose HTTP status reflects readiness
/// belongs on [`Self::readiness`] / [`Self::with_readiness`] or
/// [`Self::rendered_readiness`] / [`Self::with_rendered_readiness`].
///
/// # Worker health server recipe
///
/// Take the lifecycle status from the worker's supervisor before moving it into
/// protected startup. The readiness probe then observes that supervisor's
/// startup approval and drain.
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
/// The in-process test below uses a standalone shutdown handle so the test
/// controls approval and drain. Readiness and the capabilities report both
/// observe that handle's lifecycle.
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
/// There is no empty or default probes-only boundary:
///
/// ```compile_fail,E0599
/// let empty = batter_axum::ProbeBoundary::new();
/// ```
///
/// ```compile_fail,E0599
/// let empty = batter_axum::ProbeBoundary::default();
/// ```
///
/// Guarded routes and route groups cannot enter a probes-only boundary:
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
/// Raw strings cannot cross the probe-path boundary:
///
/// ```compile_fail,E0308
/// use batter_axum::ProbeBoundary;
///
/// let _ = ProbeBoundary::liveness("/{*path}");
/// ```
///
/// Discarding a configured boundary is rejected under `unused_must_use`:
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

    /// Start a probes-only boundary with an always-`200` synchronous rendered
    /// probe at a validated literal path.
    ///
    /// Use this for a rendered liveness probe or a fixed-shape diagnostics /
    /// capabilities report sampled synchronously from in-memory observers.
    /// `render` follows the exact contract of
    /// [`HttpBoundary::with_rendered_liveness`](super::HttpBoundary::with_rendered_liveness):
    /// it receives request metadata without the body or private operational
    /// records, the boundary forces status `200` and removes any
    /// [`HttpObservationLevel`](crate::HttpObservationLevel) override so the
    /// completion event stays at `INFO`, and it must not block the runtime.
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

    /// Start a probes-only boundary with a rendered readiness probe at a
    /// validated literal path.
    ///
    /// `render` follows the exact contract of
    /// [`HttpBoundary::with_rendered_readiness`](super::HttpBoundary::with_rendered_readiness):
    /// it receives one fresh [`ReadinessDecision`] and sanitized request
    /// metadata, while `policy` owns the status (`200` or `503`), decision
    /// extension and observation severity.
    pub fn rendered_readiness<E, F>(path: ProbePath, policy: ReadinessPolicy<E>, render: F) -> Self
    where
        E: Send + Sync + 'static,
        F: Fn(ReadinessDecision, &Parts) -> Response + Send + Sync + 'static,
    {
        Self {
            probes: Probes::rendered_readiness(path, policy, render),
        }
    }

    /// Give every response the assembled router returns the selected
    /// private-response policy: probe answers, `405` method rejections and
    /// `404` unmatched paths.
    ///
    /// Unlike [`HttpBoundary::with_probe_response_policy`](super::HttpBoundary::with_probe_response_policy),
    /// which covers probes only because route groups and fallbacks keep their
    /// own policies, a probes-only boundary has no guarded routes, so this
    /// selection covers every routed request without duplicating the policy in
    /// a fallback renderer. A renderer may still apply the same policy itself;
    /// values are set, not appended, so headers stay single-valued.
    ///
    /// The guarantee ends at the router. A connection error the HTTP server
    /// answers before any request reaches it, such as Hyper's HTTP/1 `400`
    /// for a malformed request or `431` for oversized headers, carries neither
    /// these headers nor a generated request ID, and emits no completion event.
    ///
    /// The selection is opt-in: without it, responses carry no private-response
    /// headers unless a renderer sets them. Selecting twice keeps the last
    /// policy.
    pub fn with_response_policy(mut self, policy: PrivateResponsePolicy) -> Self {
        self.probes.set_policy(policy);
        self
    }

    /// Add an empty-body liveness probe at a distinct validated literal path.
    pub fn with_liveness(mut self, path: ProbePath) -> Result<Self, ProbeRegistrationError> {
        self.probes = self.probes.add_liveness(path)?;
        Ok(self)
    }

    /// Add an always-`200` synchronous rendered probe (liveness or diagnostics
    /// report) at a distinct validated literal path.
    ///
    /// See [`Self::rendered_liveness`] and
    /// [`HttpBoundary::with_rendered_liveness`](super::HttpBoundary::with_rendered_liveness)
    /// for the renderer contract.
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

    /// Add a rendered readiness probe at a distinct validated literal path.
    ///
    /// See [`Self::rendered_readiness`] and
    /// [`HttpBoundary::with_rendered_readiness`](super::HttpBoundary::with_rendered_readiness)
    /// for the renderer contract.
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

    /// Seal the probes-only boundary with optional private-response headers
    /// inside outermost correlation and single HTTP observation.
    ///
    /// Every probe path was validated and deduplicated before assembly, and at
    /// least one probe is present by construction, so assembly is synchronous
    /// and infallible.
    pub fn assemble(self) -> AssembledHttp {
        let router = self
            .probes
            .into_layered_router()
            .layer(middleware::from_fn(operational_http));
        AssembledHttp { router }
    }
}
