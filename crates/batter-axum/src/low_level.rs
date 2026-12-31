//! Caller-ordered HTTP composition helpers for cases [`HttpBoundary`](crate::HttpBoundary) and
//! [`ProbeBoundary`](crate::ProbeBoundary) cannot express. Callers own layer order, probe
//! exclusion, and fallback coverage; each item documents its ordering obligations.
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

/// Apply lifecycle admission and a response-construction deadline for ordinary responses without HTTP
/// observation. Layer inside [`operational_http`] and outside guarded routes/fallback, keeping
/// probes outside; inserts `OperationContext` and [`RequestInterruptionResponder`].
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
pub async fn request_admission(
    State(policy): State<RequestPolicy>,
    request: Request,
    next: Next,
) -> Response {
    with_current_dispatch(request_admission_inner(policy, request, next)).await
}

struct Parent(std::sync::Weak<crate::Completion>);

impl Clone for Parent {
    fn clone(&self) -> Self {
        // Only forwarding the original request nests admission. A new request
        // built with cloned extensions must not share the original observer.
        Self(std::sync::Weak::new())
    }
}

async fn request_admission_inner(policy: RequestPolicy, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let Some(deadline) = Instant::now().checked_add(policy.budget) else {
        return policy.render_failure(HttpFailure::Internal, &parts);
    };
    let root = batter_core::operation::RootDeadline::at(deadline);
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
    let parent = parts
        .extensions
        .get::<Parent>()
        .and_then(|parent| parent.0.upgrade());
    let outermost = parent.is_none();
    let completion = parent.unwrap_or_default();
    let mut responder = RequestInterruptionResponder::from_policy(&policy, &parts);
    responder.1 = std::sync::Arc::downgrade(&completion);
    let mut request = Request::from_parts(parts, body);
    request.extensions_mut().insert(Parent(responder.1.clone()));
    request.extensions_mut().insert(responder.clone());
    let interruption = responder.clone();
    let mut response = batter_core::operation::low_level::run_resolved_value(
        &context,
        "http.response_construction",
        |scope| async move {
            admitted::record(&mut request, scope.clone(), interruption, recorded);
            request.extensions_mut().insert(scope);
            Ok::<_, Infallible>(next.run(request).await)
        },
        |result| resolve_response(result, &responder, &context),
    )
    .await;
    if outermost {
        response.extensions_mut().remove::<crate::Acknowledged>();
        completion.notify(&response);
    }
    response
}

fn resolve_response(
    result: Result<Response, OperationError<Infallible>>,
    responder: &RequestInterruptionResponder,
    context: &batter_core::operation::OperationContext,
) -> batter_core::operation::low_level::ResolvedOutcome<Response> {
    use batter_core::operation::low_level::ResolvedOutcome;
    let reason = match result {
        Ok(mut response) => {
            let acknowledged = response
                .extensions()
                .get::<crate::Acknowledged>()
                .is_some_and(|mark| mark.0.ptr_eq(&responder.1));
            let rendered = response
                .extensions_mut()
                .remove::<crate::RenderedInterruption>();
            if let Some(crate::RenderedInterruption(reason)) = rendered {
                return ResolvedOutcome::Interrupted {
                    reason,
                    value: response,
                };
            }
            if acknowledged {
                return ResolvedOutcome::Succeeded(response);
            }
            match context.check() {
                Ok(()) => return ResolvedOutcome::Succeeded(response),
                Err(reason) => reason,
            }
        }
        Err(OperationError::Interrupted(reason)) => reason,
        Err(OperationError::Failed(never)) => match never {},
    };
    ResolvedOutcome::Interrupted {
        reason,
        value: responder.render_response(reason),
    }
}
