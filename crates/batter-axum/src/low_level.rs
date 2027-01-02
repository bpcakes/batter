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

use crate::{
    AdmissionResponse, Completion, CompletionGuard, HttpFailure, RequestInterruptionResponder,
    RequestPolicy, admitted, completion::resolve_response,
};
use axum::{
    extract::{MatchedPath, Request, State},
    middleware::Next,
    response::Response,
};
use batter_core::{
    operation::{Interruption, OperationContext},
    telemetry::with_current_dispatch,
};
use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::Weak,
};
use tokio::time::Instant;

mod router_client;

pub use crate::correlation::{operational_http, operational_http_with_quota};
pub use crate::readiness::dependency_readiness;
pub use crate::serving::{ForcedCloseIo, register_http_in, register_http_with_connect_info_in};
pub use router_client::RouterClient;

/// Apply lifecycle admission and a response-construction deadline (503 on timeout) without HTTP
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
    let acknowledges = policy.acknowledges.clone();
    run_root(policy, request, |request, scope, owner| async move {
        let Some(acknowledges) = acknowledges else {
            let response = next.run(request).await;
            return Ok(AdmissionResponse::from_middleware(response, owner));
        };
        let method = request.method().clone();
        let route = request.extensions().get::<MatchedPath>().cloned();
        let response = within_budget(&scope, next.run(request)).await?;
        Ok(AdmissionResponse::from_middleware(response, owner.clone())
            .acknowledged_by(owner, |response| {
                acknowledges(&method, route.as_ref(), response)
            }))
    })
    .await
}

/// Run one terminal handler under admission, inside [`operational_http`]. Return an owned
/// [`AdmissionResponse`] before ordinary response middleware runs. Each call starts a new
/// completion, even if the request contains extensions copied from another admission.
pub async fn admit_response<Fut>(
    policy: RequestPolicy,
    request: Request,
    handler: impl FnOnce(Request) -> Fut,
) -> Response
where
    Fut: Future<Output = AdmissionResponse>,
{
    run_root(policy, request, |request, scope, _| {
        run_typed_handler(request, scope, handler)
    })
    .await
}

async fn run_root<Fut>(
    policy: RequestPolicy,
    request: Request,
    handler: impl FnOnce(Request, OperationContext, Weak<Completion>) -> Fut,
) -> Response
where
    Fut: Future<Output = Result<AdmissionResponse, Interruption>>,
{
    with_current_dispatch(async move {
        let (completion, registration) = CompletionGuard::start();
        let response = run_admission(policy, request, registration.clone(), |request, scope| {
            handler(request, scope, registration)
        })
        .await
        .into_unacknowledged();
        completion.notify(&response);
        response
    })
    .await
}

/// Apply another policy within [`admit_response`], sharing its final observer and receipt scope.
/// Pass the enclosing responder explicitly and return the decision unchanged to forward it.
/// Use [`admit_response`] for a separate request.
pub async fn admit_nested_response<Fut>(
    parent: &RequestInterruptionResponder,
    policy: RequestPolicy,
    request: Request,
    handler: impl FnOnce(Request) -> Fut,
) -> AdmissionResponse
where
    Fut: Future<Output = AdmissionResponse>,
{
    with_current_dispatch(run_admission(
        policy,
        request,
        parent.completion.clone(),
        |request, scope| run_typed_handler(request, scope, handler),
    ))
    .await
}

async fn run_typed_handler<Fut>(
    request: Request,
    scope: OperationContext,
    handler: impl FnOnce(Request) -> Fut,
) -> Result<AdmissionResponse, Interruption>
where
    Fut: Future<Output = AdmissionResponse>,
{
    within_budget(&scope, async move { handler(request).await }).await
}

// A handler can wake itself before Tokio drives the deadline timer. Only a
// poll that begins within budget can return a late acknowledgement.
async fn within_budget<T>(
    scope: &OperationContext,
    handler: impl Future<Output = T>,
) -> Result<T, Interruption> {
    let mut handler = pin!(handler);
    poll_fn(|cx| {
        scope.check()?;
        handler.as_mut().poll(cx).map(Ok)
    })
    .await
}

async fn run_admission<Fut>(
    policy: RequestPolicy,
    request: Request,
    completion: Weak<Completion>,
    handler: impl FnOnce(Request, OperationContext) -> Fut,
) -> AdmissionResponse
where
    Fut: Future<Output = Result<AdmissionResponse, Interruption>>,
{
    let (parts, body) = request.into_parts();
    let Some(deadline) = Instant::now().checked_add(policy.budget) else {
        return policy.render_failure(HttpFailure::Internal, &parts).into();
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
        return policy
            .render_failure(HttpFailure::Unavailable, &parts)
            .into();
    };
    let context = owner.into_context();
    let responder = RequestInterruptionResponder::from_policy(&policy, &parts, completion);
    let mut request = Request::from_parts(parts, body);
    request.extensions_mut().insert(responder.clone());
    let interruption = responder.clone();
    batter_core::operation::low_level::run_resolved_value(
        &context,
        "http.response_construction",
        |scope| async move {
            admitted::record(&mut request, scope.clone(), interruption, recorded);
            request.extensions_mut().insert(scope.clone());
            handler(request, scope).await
        },
        |result| resolve_response(result, &responder, &context),
    )
    .await
}
