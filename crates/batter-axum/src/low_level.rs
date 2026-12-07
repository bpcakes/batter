//! Deliberately caller-ordered HTTP composition.
//!
//! [`HttpBoundary`](crate::HttpBoundary) and
//! [`ProbeBoundary`](crate::ProbeBoundary) are the canonical paths: they own
//! the layer order, keep probes outside admission and consume into protected
//! serving or an opaque [`InProcessClient`](crate::InProcessClient). The
//! helpers in this module are the low-level escape hatch for compositions that
//! boundary cannot express. They are not equivalent to the protected path: each
//! one leaves an ordering, placement or lifecycle obligation with the caller,
//! documented on the item itself.
//!
//! Choosing this module is choosing those obligations. A composition assembled
//! here can put a probe inside an admission gate, place admission outside
//! correlation so rejections lose their generated identity, or append routes
//! that bypass every layer. None of that is reachable through
//! [`HttpBoundary`](crate::HttpBoundary).
//!
//! Supported value and policy types are *not* here: they stay at the crate
//! root, where the canonical path also uses them.
//!
//! [`RouterClient`] is the one transport here: an in-process request client
//! over a caller-composed router. It owns the arrival-shaped entry check and
//! one-time router preparation that the protected
//! [`InProcessClient`](crate::InProcessClient) delegates to, and establishes
//! nothing about the router's composition.
//!
//! [`ForcedCloseIo`] is the one I/O type here: what every registered server
//! gives Hyper for an accepted connection. It is named only to recover the
//! listener's own I/O from an upgraded connection, which also takes that
//! connection out of the forced connection close.
//!
//! Migration: before assembly was sealed, every helper in this module was
//! exported at the crate root. A `use batter_axum::<helper>` or
//! `batter::axum::<helper>` import now fails to resolve; the replacement is the
//! same name under `batter_axum::low_level` or `batter::axum::low_level`, with
//! unchanged behavior and caller obligations.
//!
//! Migration: six helpers are removed from this module; each replacement's
//! rustdoc repeats its old name:
//!
//! - `observe_http`: [`operational_http`], which observes once and also owns
//!   correlation.
//! - `request_scope`: [`request_admission`] as a route layer inside
//!   [`operational_http`].
//! - `readiness`: [`dependency_readiness`] with
//!   [`ReadinessPolicy::lifecycle_only`](crate::ReadinessPolicy::lifecycle_only),
//!   or [`HttpBoundary::with_readiness`](crate::HttpBoundary::with_readiness).
//! - `liveness`: [`HttpBoundary::with_liveness`](crate::HttpBoundary::with_liveness).
//! - `read_unchecked_cookie`:
//!   [`BrowserCredentials::cookie`](crate::browser::BrowserCredentials::cookie).
//! - `register_http`: [`register_http_in`], which accepts the same
//!   `&mut Supervisor`.
//!
//! Each removed name has its own control, so one returning item cannot hide
//! behind another still-absent name:
//!
//! ```compile_fail,E0432
//! use batter_axum::low_level::observe_http;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::low_level::request_scope;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::low_level::readiness;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::low_level::liveness;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::low_level::read_unchecked_cookie;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::low_level::register_http;
//! ```
//!
//! None of the remaining helpers has a crate-root alias, so a canonical
//! composition cannot reach one by import alone. Each alias has its own
//! control:
//!
//! ```compile_fail,E0432
//! use batter_axum::request_admission;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::operational_http;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::operational_http_with_quota;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::dependency_readiness;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::register_http_in;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::register_http_with_connect_info_in;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::RouterClient;
//! ```
//!
//! ```compile_fail,E0432
//! use batter_axum::ForcedCloseIo;
//! ```

use crate::{HttpFailure, RequestInterruptionResponder, RequestPolicy, admitted};
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use batter_core::{operation::OperationError, telemetry::with_current_dispatch};
use std::convert::Infallible;
use tokio::time::Instant;

mod router_client;

pub use crate::correlation::{operational_http, operational_http_with_quota};
pub use crate::readiness::dependency_readiness;
pub use crate::serving::{ForcedCloseIo, register_http_in, register_http_with_connect_info_in};
pub use router_client::RouterClient;

/// Apply lifecycle admission and a fixed deadline without HTTP observations.
///
/// Use with `axum::middleware::from_fn_with_state(policy, request_admission)`.
/// Keep probes outside admission, but assemble the guarded fallback before
/// applying this layer so unmatched application requests cannot bypass the
/// lifecycle gate. Install [`operational_http`] outside it, after every route,
/// probe and fallback is assembled, so admission rejections, probes and
/// guarded fallbacks are observed once with generated correlation.
/// [`HttpBoundary`](crate::HttpBoundary) owns that placement:
///
/// ```
/// use axum::{Router, http::StatusCode, middleware, routing::get};
/// use batter_core::lifecycle::ShutdownHandle;
/// use batter_axum::{
///     ReadinessPolicy, RequestPolicy, ResponseConstructionBudget,
///     low_level::{dependency_readiness, operational_http, request_admission},
/// };
/// use std::{convert::Infallible, time::Duration};
/// # fn main() -> Result<(), batter_core::ConfigurationError> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let budget = ResponseConstructionBudget::new(Duration::from_secs(2))?;
/// let guarded = Router::new()
///     .route("/work", get(|| async { "ok" }))
///     .fallback(|| async { StatusCode::NOT_FOUND })
///     .layer(middleware::from_fn_with_state(
///         RequestPolicy::new(control.operation_admission(), budget),
///         request_admission,
///     ));
/// let app: Router = Router::new()
///     .route("/live", get(|| async { StatusCode::OK }))
///     .route("/ready", get(dependency_readiness::<Infallible>))
///     .with_state(ReadinessPolicy::lifecycle_only(control.status()))
///     .merge(guarded)
///     .layer(middleware::from_fn(operational_http));
/// # Ok(())
/// # }
/// ```
///
/// Inside [`operational_http`], as correlation requires, admitted handlers
/// extract [`AdmittedRequest`](crate::AdmittedRequest); without that wrapper outside this layer no
/// admitted request is recorded and the extractor rejects. The native
/// `OperationContext` and [`RequestInterruptionResponder`] extensions are also
/// inserted for adapters and existing handlers; inner layers can replace them.
/// A Ready state read is the admission point; a request racing shutdown may
/// enter if that read occurred first. Existing admitted work is not cancelled
/// by drain. The child context is cancelled on completion/drop of the response
/// future.
/// The deadline ends at response construction, not body streaming or WebSockets.
/// Infrastructure timeouts use 503, not 408 (client upload timeout) or an
/// invented guarantee that retrying a write is safe. No Retry-After is added.
/// Custom rendering applies to every infrastructure failure generated here.
/// Operation events and full inner-future destruction retain the first-poll
/// subscriber. This middleware does not create a `batter.http` span or HTTP event.
///
/// Migration: `batter_axum::request_admission` moved to
/// `batter_axum::low_level::request_admission` with the same caller obligations.
///
/// Migration: `batter_axum::low_level::request_scope`, which combined this
/// layer with a plain observer, is removed. Install this layer with
/// `route_layer` and [`operational_http`] outside it, which keeps the single
/// completion event and adds correlation to admission rejections.
pub async fn request_admission(
    State(policy): State<RequestPolicy>,
    request: Request,
    next: Next,
) -> Response {
    with_current_dispatch(request_admission_inner(policy, request, next)).await
}

async fn request_admission_inner(policy: RequestPolicy, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let Some(deadline) = Instant::now().checked_add(policy.budget) else {
        return policy.render_failure(HttpFailure::Internal, &parts);
    };
    let root = batter_core::operation::RootDeadline::at(deadline);
    // Only a recorded request can start an owned body, so only it takes the
    // continuation that body starts from.
    let admitted = match admitted::recorded_under(&parts.extensions) {
        Some(correlation_id) => {
            batter_core::lifecycle::low_level::admit_root_with_continuation(&policy.admission, root)
                .map(|(owner, continuation)| (owner, Some((correlation_id, continuation))))
        }
        None => policy.admission.admit_root(root).map(|owner| (owner, None)),
    };
    let Ok((owner, recorded)) = admitted else {
        return policy.render_failure(HttpFailure::Unavailable, &parts);
    };
    let context = owner.into_context();
    // One request-scoped capability owns both the policy and the original parts.
    let responder = RequestInterruptionResponder::from_policy(&policy, &parts);
    let mut request = Request::from_parts(parts, body);
    request.extensions_mut().insert(responder.clone());
    let interruption = responder.clone();
    batter_core::operation::low_level::run_resolved_value(
        &context,
        "http.response_construction",
        |scope| async move {
            admitted::record(&mut request, scope.clone(), interruption, recorded);
            request.extensions_mut().insert(scope);
            Ok::<_, Infallible>(next.run(request).await)
        },
        |result| resolve_response(result, &responder),
    )
    .await
}

fn resolve_response(
    result: Result<Response, OperationError<Infallible>>,
    responder: &RequestInterruptionResponder,
) -> batter_core::operation::low_level::ResolvedOutcome<Response> {
    use batter_core::operation::low_level::ResolvedOutcome;
    match result {
        Ok(mut response) => match response
            .extensions_mut()
            .remove::<crate::RenderedInterruption>()
        {
            Some(crate::RenderedInterruption(reason)) => ResolvedOutcome::Interrupted {
                reason,
                value: response,
            },
            None => ResolvedOutcome::Succeeded(response),
        },
        Err(OperationError::Interrupted(reason)) => ResolvedOutcome::Interrupted {
            reason,
            value: responder.render_response(reason),
        },
        Err(OperationError::Failed(never)) => match never {},
    }
}
