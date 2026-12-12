use crate::{HttpFailure, HttpObservationLevel, RequestPolicy, observation::ObservationState};
use axum::{
    extract::{FromRequestParts, Request, State},
    http::request::Parts,
    middleware::Next,
    response::Response,
};
use std::{any::Any, sync::Arc};
use tracing::Level;

/// Per-request decision returned by the callback in [`GroupGate::new`].
pub enum Gated<V> {
    /// Continue with this one captured value, shared by all [`GateView`] extractions.
    Serve(V),
    /// Drop the request body and render [`HttpFailure::Disabled`].
    Disabled,
}

/// Experimental gate that captures once after admission and before browser checks for every
/// method. Probes and metadata fallbacks bypass it. The callback must stay fast and
/// nonblocking. Panics propagate and produce a dropped completion.
///
/// ```
/// use axum::routing::get;
/// use batter_axum::{GateView, Gated, GroupGate, GroupPolicy, GuardedRouter,
///     HttpBoundary, RequestPolicy, ResponseConstructionBudget, RouteGroup};
/// use batter_core::lifecycle::ShutdownHandle;
/// use std::time::Duration;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let request = RequestPolicy::new(control.operation_admission(),
///     ResponseConstructionBudget::new(Duration::from_secs(1))?);
/// let gate = GroupGate::new(|| Gated::Serve(42_u64));
/// let routes = GuardedRouter::new().route("/work", get(|view: GateView<u64>| async move {
///     view.value().to_string()
/// }));
/// let client = HttpBoundary::new(request.clone())
///     .with_group(RouteGroup::new("work", GroupPolicy::gated(request, gate), routes))?
///     .assemble(GuardedRouter::new()).await?.in_process();
/// # let _ = client;
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0599
/// use batter_axum::{RequestPolicy, GroupGate};
/// fn invalid(request: RequestPolicy, gate: GroupGate) { request.with_flags(gate); }
/// ```
///
/// ```compile_fail,E0599
/// use batter_axum::{RequestPolicy, GroupGate};
/// fn invalid(request: RequestPolicy, gate: GroupGate) { request.with_gate(gate); }
/// ```
///
/// ```compile_fail,E0599
/// use batter_axum::{RequestPolicy, GroupGate, GroupPolicy};
/// fn invalid(request: RequestPolicy, gate: GroupGate) {
///     GroupPolicy::new(request).with_gate(gate);
/// }
/// ```
#[derive(Clone)]
#[must_use = "pass the gate to GroupPolicy::gated or GroupPolicy::browser_gated"]
pub struct GroupGate {
    capture: Arc<dyn Fn() -> Gated<GateRecord> + Send + Sync>,
    disabled_level: Level,
}

impl GroupGate {
    /// Runs a synchronous capture without request metadata. All extractions borrow the same
    /// value, so `V` need not implement `Clone`.
    pub fn new<V: Send + Sync + 'static>(
        capture: impl Fn() -> Gated<V> + Send + Sync + 'static,
    ) -> Self {
        Self {
            capture: Arc::new(move || match capture() {
                Gated::Serve(value) => Gated::Serve(GateRecord(Arc::new(value))),
                Gated::Disabled => Gated::Disabled,
            }),
            disabled_level: Level::INFO,
        }
    }

    /// Sets the completion level for disabled requests, overriding the renderer’s level. Use
    /// WARN to keep disabled requests visible under `batter=warn`. The renderer still chooses
    /// the response status.
    ///
    /// ```compile_fail
    /// #![deny(unused_must_use)]
    /// use batter_axum::GroupGate;
    /// fn discarded(gate: GroupGate) { gate.with_disabled_level(tracing::Level::WARN); }
    /// ```
    #[must_use = "retain the configured gate; discarding it loses the selected level"]
    pub fn with_disabled_level(mut self, level: Level) -> Self {
        self.disabled_level = level;
        self
    }
}

#[derive(Clone)]
pub(crate) struct GateRecord(pub(crate) Arc<dyn Any + Send + Sync>);

/// Extracts the value captured by this route group’s [`GroupGate`]. Repeated extractions share
/// it. A missing or mismatched type yields a sanitized 500 and records
/// `gate_outcome="unmatched_view"`.
///
/// ```compile_fail,E0277
/// use axum::extract::Request;
/// use batter_axum::GateView;
/// fn transplant(view: GateView<u64>, mut request: Request) {
///     request.extensions_mut().insert(view);
/// }
/// ```
///
/// ```compile_fail,E0423
/// use batter_axum::GateView;
/// fn forge() { let view = GateView(std::sync::Arc::new(42_u64)); }
/// ```
pub struct GateView<V>(Arc<V>);

impl<V> GateView<V> {
    /// Borrow the value captured once for this request.
    pub fn value(&self) -> &V {
        &self.0
    }
}

impl<S: Send + Sync, V: Send + Sync + 'static> FromRequestParts<S> for GateView<V> {
    type Rejection = HttpFailure;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let view = parts
            .extensions
            .get::<GateRecord>()
            .and_then(|record| record.0.clone().downcast::<V>().ok())
            .map(Self);
        if view.is_none()
            && let Some(observation) = parts.extensions.get::<ObservationState>()
        {
            observation.record_gate_unmatched();
        }
        view.ok_or(HttpFailure::Internal)
    }
}

// Keep the boundary’s dispatch active through destruction as well as polling.
pub(super) async fn run(
    State((gate, policy)): State<(GroupGate, RequestPolicy)>,
    mut request: Request,
    next: Next,
) -> Response {
    match (gate.capture)() {
        Gated::Serve(record) => {
            request.extensions_mut().insert(record);
            next.run(request).await
        }
        Gated::Disabled => {
            let (parts, body) = request.into_parts();
            if let Some(observation) = parts.extensions.get::<ObservationState>() {
                observation.record_gate_disabled();
            }
            drop(body);
            let mut response = policy.render_failure(HttpFailure::Disabled, &parts);
            response
                .extensions_mut()
                .insert(HttpObservationLevel(gate.disabled_level));
            response
        }
    }
}

#[cfg(test)]
mod tests;
