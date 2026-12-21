use crate::{ReadinessDecision, ReadinessPolicy, browser::PrivateResponsePolicy};
use assembly::Assembling;
use axum::{http::request::Parts, response::Response};
use group::DEFAULT_GROUP;
use std::{error::Error, fmt};

mod assembled;
mod assembly;
mod client;
mod declared;
mod fallback;
pub(crate) mod gate;
mod group;
mod guarded;
mod inventory;
mod pattern;
mod probe;
mod probes_only;
#[cfg(test)]
mod tests;

pub use assembled::AssembledHttp;
pub use client::{InProcessClient, InProcessRefusal};
pub use declared::{RouteInventory, RouteInventoryError};
pub use gate::{GateView, Gated, GroupGate};
pub use group::{BrowserPolicy, GroupPolicy, MutationCheckWaiver, RouteGroup, RouteGroupError};
pub use guarded::GuardedRouter;
pub use probe::{ProbePath, ProbePathError, ProbeRegistrationError};
pub use probes_only::ProbeBoundary;

/// Sanitized failure to combine probes with guarded application routes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum BoundaryAssemblyError {
    /// A guarded route in any route group can match a path reserved for a
    /// public probe.
    GuardedProbePath,
    /// A rendered fallback was declared twice, or combined with a guarded
    /// root or nested fallback. Choose exactly one fallback mode.
    ConflictingFallback,
    /// Routes of two route groups, named in declaration order, can match the
    /// same request path. The routes passed to `assemble` are named `default`.
    OverlappingGroupPaths {
        /// The group declared first.
        first: &'static str,
        /// The group declared later.
        second: &'static str,
    },
    /// A [`GuardedRouter::from_router`] router fails to route a pattern in its [`RouteInventory`].
    RouteInventoryMismatch {
        /// The group containing the admitted router.
        group: &'static str,
    },
    /// Declared routes of a router admitted with [`GuardedRouter::from_router`]
    /// can match the same request path as other routes of the same group.
    OverlappingRouteInventory {
        /// The group containing the overlapping routes.
        group: &'static str,
    },
}

impl fmt::Display for BoundaryAssemblyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GuardedProbePath => {
                formatter.write_str("guarded route conflicts with a probe path")
            }
            Self::ConflictingFallback => {
                formatter.write_str("rendered fallback conflicts with another fallback")
            }
            Self::OverlappingGroupPaths { first, second } => write!(
                formatter,
                "route groups {first} and {second} can match the same path"
            ),
            Self::RouteInventoryMismatch { group } => write!(
                formatter,
                "route inventory in group {group} does not match its router"
            ),
            Self::OverlappingRouteInventory { group } => write!(
                formatter,
                "route inventory in group {group} can match the same path as other routes of that group"
            ),
        }
    }
}

impl Error for BoundaryAssemblyError {}

/// Correlates and observes every HTTP request. Probes run outside group admission.
/// Groups run admission, an optional [`GroupGate`], browser mutation checks, then application routes.
/// Use [`ProbeBoundary`] for probes alone or [`crate::low_level`] for custom layouts.
///
/// ```
/// use axum::routing::get;
/// use batter_core::{
///     health::{HealthMonitor, HealthPolicy},
///     lifecycle::ShutdownHandle,
/// };
/// use batter_axum::{
///     AdmittedRequest, HttpBoundary, ProbePath, ReadinessPolicy, RequestPolicy,
///     ResponseConstructionBudget,
/// };
/// use std::{convert::Infallible, time::Duration};
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let second = Duration::from_secs(1);
/// let policy = HealthPolicy::new(second, second, second * 3, second)?;
/// let monitor = HealthMonitor::new(policy, || async { Ok::<_, Infallible>(()) });
/// let guarded = batter_axum::GuardedRouter::new().route(
///     "/work",
///     get(|admitted: AdmittedRequest| async move {
///         admitted.context().check().expect("admitted context");
///         "ok"
///     }),
/// );
/// let budget = ResponseConstructionBudget::new(second)?;
/// let assembled = HttpBoundary::new(RequestPolicy::new(control.operation_admission(), budget))
///     .with_liveness(ProbePath::new("/live")?)?
///     .with_readiness(
///         ProbePath::new("/ready")?,
///         ReadinessPolicy::new(control.status(), monitor.reader()),
///     )?
///     .assemble(guarded)
///     .await?;
/// // Inside protected startup: assembled.register_in(scope, "http", listener)?;
/// # let _ = assembled.in_process();
/// # drop(monitor);
/// # Ok(()) }
/// ```
#[must_use = "assemble the boundary into a router and register it"]
pub struct HttpBoundary {
    policy: GroupPolicy,
    groups: Vec<RouteGroup>,
    probes: probe::Probes,
    fallback: Option<fallback::RenderedFallback>,
}

impl HttpBoundary {
    /// Starts a boundary whose default group uses `policy`, with no named groups or probes.
    /// Pass [`GroupPolicy::browser`] for browser policy; use [`ProbeBoundary`] for probes only.
    pub fn new(policy: impl Into<GroupPolicy>) -> Self {
        Self {
            policy: policy.into(),
            groups: Vec::new(),
            probes: probe::Probes::new(),
            fallback: None,
        }
    }

    /// Opt-in private-response header policy for all probe responses, including `405` rejections.
    /// Leaves status, readiness decisions, `Allow`, and outside-admission placement unchanged;
    /// does not apply to route groups or unmatched fallbacks (last call wins).
    ///
    /// ```
    /// use axum::{body::Body, extract::Request, http::Method, routing::get};
    /// use batter_core::lifecycle::ShutdownHandle;
    /// use batter_axum::{
    ///     GuardedRouter, HttpBoundary, ProbePath, RequestPolicy,
    ///     ResponseConstructionBudget, browser::PrivateResponsePolicy,
    /// };
    /// use std::time::Duration;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    /// approval.approve();
    /// let budget = ResponseConstructionBudget::new(Duration::from_secs(1))?;
    /// let client = HttpBoundary::new(RequestPolicy::new(control.operation_admission(), budget))
    ///     .with_probe_response_policy(PrivateResponsePolicy::NoReferrer)
    ///     .with_liveness(ProbePath::new("/live")?)?
    ///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
    ///     .await?
    ///     .in_process();
    /// let rejected = client
    ///     .request(
    ///         Request::builder()
    ///             .method(Method::POST)
    ///             .uri("/live")
    ///             .body(Body::empty())?,
    ///     )
    ///     .await;
    /// // The method rejection keeps its own status and gains the policy.
    /// assert_eq!(rejected.status(), 405);
    /// assert_eq!(rejected.headers()["cache-control"], "no-store");
    /// assert_eq!(rejected.headers()["referrer-policy"], "no-referrer");
    /// # Ok(()) }
    /// ```
    pub fn with_probe_response_policy(mut self, policy: PrivateResponsePolicy) -> Self {
        self.probes.set_policy(policy);
        self
    }

    /// Adds a named [`RouteGroup`] with its own request and browser policy.
    /// Rejects reserved/duplicate names (`default`), empty groups, fallbacks, or path overlaps.
    pub fn with_group(mut self, group: RouteGroup) -> Result<Self, RouteGroupError> {
        group.validate()?;
        if group.name == DEFAULT_GROUP || self.groups.iter().any(|known| known.name == group.name) {
            return Err(RouteGroupError::DuplicateName(group.name));
        }
        self.groups.push(group);
        Ok(self)
    }

    /// Mounts the liveness probe at a validated literal `path` outside admission, returning an
    /// empty `200`. Use [`Self::with_rendered_liveness`] to supply a custom body.
    ///
    /// ```compile_fail,E0308
    /// # use batter_axum::{HttpBoundary, RequestPolicy};
    /// # fn invalid(boundary: HttpBoundary) {
    /// boundary.with_liveness("/{*path}");
    /// # }
    /// ```
    pub fn with_liveness(mut self, path: ProbePath) -> Result<Self, ProbeRegistrationError> {
        self.probes = self.probes.add_liveness(path)?;
        Ok(self)
    }

    /// Mounts a synchronous always-`200` probe at `path` outside admission using `render` for body
    /// and headers. `render` receives request metadata only and must not block; the boundary
    /// overrides the status to `200` and clears observation-level overrides.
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

    /// Mounts the readiness policy at a validated literal `path` outside admission, returning an
    /// empty `200` or `503`. Use [`Self::with_rendered_readiness`] to supply a custom body.
    pub fn with_readiness<E: Send + Sync + 'static>(
        mut self,
        path: ProbePath,
        policy: ReadinessPolicy<E>,
    ) -> Result<Self, ProbeRegistrationError> {
        self.probes = self.probes.add_readiness(path, policy)?;
        Ok(self)
    }

    /// Mounts the readiness policy at `path` outside admission, rendering body and headers via
    /// synchronous non-blocking `render`. Evaluates one fresh [`ReadinessDecision`] per request
    /// and enforces [`crate::readiness_status`] (`200`/`503`), decision, and severity extensions.
    ///
    /// ```
    /// use axum::{
    ///     Json,
    ///     http::request::Parts,
    ///     response::{IntoResponse, Response},
    ///     routing::get,
    /// };
    /// use batter_axum::{
    ///     CorrelationId, GuardedRouter, HttpBoundary, ProbePath, ReadinessDecision,
    ///     ReadinessPolicy, RequestPolicy, ResponseConstructionBudget,
    /// };
    /// use batter_core::{
    ///     health::{HealthMonitor, HealthPolicy},
    ///     lifecycle::ShutdownHandle,
    ///     readiness::{ReadinessCondition, ReadinessUnreadyReason},
    /// };
    /// use serde::Serialize;
    /// use std::{
    ///     convert::Infallible,
    ///     sync::{Arc, atomic::{AtomicBool, Ordering}},
    ///     time::Duration,
    /// };
    ///
    /// /// The application's documented probe body.
    /// #[derive(Serialize)]
    /// struct ProbeBody {
    ///     status: &'static str,
    ///     request_id: Option<String>,
    /// }
    ///
    /// fn probe_body(status: &'static str, parts: &Parts) -> Response {
    ///     let request_id = parts.extensions.get::<CorrelationId>().map(|id| id.to_string());
    ///     Json(ProbeBody { status, request_id }).into_response()
    /// }
    ///
    /// fn readiness_body(decision: ReadinessDecision, parts: &Parts) -> Response {
    ///     let status = match decision {
    ///         ReadinessDecision::Ready => "ready",
    ///         ReadinessDecision::Unready(ReadinessUnreadyReason::Condition(condition)) => {
    ///             condition.as_str()
    ///         }
    ///         ReadinessDecision::Unready(_) => "unavailable",
    ///     };
    ///     probe_body(status, parts)
    /// }
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    /// approval.approve();
    /// let second = Duration::from_secs(1);
    /// let health = HealthPolicy::new(second, second, second * 3, second)?;
    /// let monitor = HealthMonitor::new(health, || async { Ok::<_, Infallible>(()) });
    /// // Application state that the application's own tasks keep current.
    /// let leases_valid = Arc::new(AtomicBool::new(false));
    /// let leases = leases_valid.clone();
    /// let readiness = ReadinessPolicy::new(control.status(), monitor.reader())
    ///     .with_condition(ReadinessCondition::new("key-leases")?, move || {
    ///         leases.load(Ordering::Acquire)
    ///     });
    /// let budget = ResponseConstructionBudget::new(second)?;
    /// let assembled = HttpBoundary::new(RequestPolicy::new(control.operation_admission(), budget))
    ///     .with_rendered_liveness(ProbePath::new("/live")?, |parts| probe_body("live", parts))?
    ///     .with_rendered_readiness(ProbePath::new("/ready")?, readiness, readiness_body)?
    ///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
    ///     .await?;
    /// // Inside protected startup: assembled.register_in(scope, "http", listener)?;
    /// # let _ = (assembled.in_process(), leases_valid);
    /// # drop(monitor);
    /// # Ok(()) }
    /// ```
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

    /// Validates probes and route groups without polling handlers, installs policies, and returns
    /// the sealed boundary with `guarded` as the `default` group. Rejects probe-path collisions,
    /// group path overlaps, and guarded fallbacks when [`Self::with_rendered_fallback`] is set.
    pub async fn assemble(
        self,
        guarded: GuardedRouter,
    ) -> Result<AssembledHttp, BoundaryAssemblyError> {
        let Self {
            policy,
            groups,
            probes,
            fallback,
        } = self;
        if fallback.is_some() && guarded.declares_fallback {
            return Err(BoundaryAssemblyError::ConflictingFallback);
        }
        let groups = std::iter::once(Assembling::new(DEFAULT_GROUP, policy, guarded))
            .chain(
                groups
                    .into_iter()
                    .map(|group| Assembling::new(group.name, group.policy, group.routes)),
            )
            .collect();
        let (probes, probe_paths, probe_policy) = probes.into_parts();
        let router =
            assembly::assemble(probes, probe_policy, &probe_paths, groups, fallback).await?;
        Ok(AssembledHttp { router })
    }
}
