//! Axum HTTP observation, request admission, and browser transport boundaries (Unix only).
//! Use [`HttpBoundary`] or [`ProbeBoundary`] for sealed assembly into serving or
//! [`InProcessClient`]; [`low_level`] exposes caller-ordered parts without boundary guarantees.

#![forbid(unsafe_code)]

mod admitted;
mod boundary;
mod completion;
mod correlation;
mod observation;
mod readiness;
mod rendering;
mod serving;
mod streaming;
mod unwind;

pub mod low_level;

pub mod quota_observation;

/// Browser-carried opaque credential transport primitives.
pub mod browser;

pub use admitted::{AdmittedRequest, AdmittedRequestRejection};
pub use boundary::{
    AssembledHttp, BoundaryAssemblyError, BrowserPolicy, GroupPolicy, GuardedRouter, HttpBoundary,
    InProcessClient, InProcessRefusal, MutationCheckWaiver, ProbeBoundary, ProbePath,
    ProbePathError, ProbeRegistrationError, RouteGroup, RouteGroupError, RouteInventory,
    RouteInventoryError,
};
pub use completion::AdmissionResponse;
pub use correlation::{CorrelationId, render_infrastructure_failure};
pub use readiness::{
    ReadinessDecision, ReadinessPolicy, default_readiness_level, readiness_status,
};
pub use streaming::{BodyBudget, BodyScope};

use axum::{
    Json,
    extract::MatchedPath,
    http::{Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use batter_core::{ConfigurationError, lifecycle::OperationAdmission, operation::Interruption};
use rendering::{PolicyResponse, RendererParts};
use serde::Serialize;
use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::time::Instant;
use tracing::Level;

// Recover poisoned locks: guarded state stays consistent across statements,
// so a panic elsewhere cannot leave a torn update.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

type FailureRenderer = dyn Fn(HttpFailure, &Parts) -> PolicyResponse + Send + Sync;

/// Response-extension override for HTTP completion-event severity (default: WARN for 5xx, INFO
/// otherwise, WARN on drop). Set inside [`HttpBoundary`] or [`low_level::operational_http`];
/// leaves the `batter.http` span level, HTTP status, and outcome unchanged.
///
/// ```
/// use axum::{Extension, Router, http::StatusCode, middleware, routing::get};
/// use batter_axum::{HttpObservationLevel, low_level::operational_http};
/// use tracing::Level;
///
/// let app: Router = Router::new()
///     .route("/ready", get(|| async {
///         // Application policy has identified this as expected unavailability.
///         (Extension(HttpObservationLevel(Level::INFO)), StatusCode::SERVICE_UNAVAILABLE)
///     }))
///     .layer(middleware::from_fn(operational_http));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpObservationLevel(pub Level);

/// Application-selected request deadline and lifecycle gate. Builder methods consume `self` and
/// return the updated policy.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_axum::RequestPolicy;
/// fn discarded(policy: RequestPolicy) {
///     policy.with_infrastructure_json();
/// }
/// ```
#[derive(Clone)]
#[must_use = "retain the configured policy; a discarded result keeps the previous configuration"]
pub struct RequestPolicy {
    admission: OperationAdmission,
    budget: Duration,
    failure_renderer: Option<Arc<FailureRenderer>>,
    acknowledges: Option<Arc<AcknowledgesResponse>>,
}

type AcknowledgesResponse = dyn Fn(&Method, Option<&MatchedPath>, &Response) -> bool + Send + Sync;

/// Opaque capability from [`low_level::request_admission`] to render cancellation or deadline
/// expiry under the request's policy and entry metadata (excluding private records listed by
/// [`InProcessClient::request`]); obtain via [`AdmittedRequest::interruption_responder`].
///
/// ```
/// use axum::response::Response;
/// use batter_core::operation::Interruption;
/// use batter_axum::AdmittedRequest;
///
/// fn nested_interruption(admitted: &AdmittedRequest, reason: Interruption) -> Response {
///     admitted.interruption_responder().render(reason)
/// }
/// ```
#[derive(Clone)]
pub struct RequestInterruptionResponder {
    rendering: FailureRendering,
    completion: Weak<Completion>,
}

#[derive(Clone, Copy)]
struct RenderedInterruption(Interruption);

#[derive(Clone)]
enum FailureRendering {
    Default,
    Custom {
        renderer: Arc<FailureRenderer>,
        original_parts: Arc<RendererParts>,
    },
}

impl FailureRendering {
    fn from_policy(policy: &RequestPolicy, original_parts: &Parts) -> Self {
        match &policy.failure_renderer {
            Some(renderer) => Self::Custom {
                renderer: renderer.clone(),
                original_parts: Arc::new(RendererParts::new(correlation::renderer_parts(
                    original_parts.clone(),
                ))),
            },
            None => Self::Default,
        }
    }

    fn render(&self, failure: HttpFailure) -> Response {
        match self {
            Self::Default => failure.into_response(),
            Self::Custom {
                renderer,
                original_parts,
            } => renderer(failure, &original_parts.parts).into_response(),
        }
    }
}

impl RequestInterruptionResponder {
    fn from_policy(
        policy: &RequestPolicy,
        original_parts: &Parts,
        completion: Weak<Completion>,
    ) -> Self {
        Self {
            rendering: FailureRendering::from_policy(policy, original_parts),
            completion,
        }
    }

    /// Render an ordinary Axum response with the admission policy's envelope and entry metadata.
    /// Returning it through [`low_level::request_admission`] records `reason` as the outcome.
    /// For typed handlers use [`Self::render_admission_response`].
    pub fn render(&self, reason: Interruption) -> Response {
        let mut response = self.render_response(reason);
        response
            .extensions_mut()
            .insert(RenderedInterruption(reason));
        response
    }

    /// Replace the synchronous observer under the current tracing dispatcher.
    /// Explicitly nested policies share one observer of the outer decision, including replacement interruptions.
    /// Dropping the request without a response skips notification. Delivery is not confirmed.
    ///
    /// # Errors
    /// Returns the callback unchanged if admission has closed or the dispatcher is borrowed.
    /// Register, retry or drop outside `get_default`. If another thread exits the last tracing
    /// scope during a borrow, registration can trigger the panic hook and needs unwinding to recover.
    pub fn observe_admission_response<F>(&self, observe: F) -> Result<(), F>
    where
        F: FnOnce(&Response) + Send + 'static,
    {
        let Some(completion) = self.completion.upgrade() else {
            return Err(observe);
        };
        // Keep the scope through replacement, including teardown outside the lock.
        let Some((dispatch, _scope)) = unwind::registration_dispatch() else {
            return Err(observe);
        };
        let previous = {
            let mut slot = lock(&completion.observer);
            if matches!(*slot, ObserverSlot::Closed) {
                return Err(observe);
            }
            let observer = Observer {
                dispatch,
                callback: Some(Box::new(observe)),
            };
            std::mem::replace(&mut *slot, ObserverSlot::Registered(observer))
        };
        // Captures can re-enter registration or panic on drop. Release the lock first.
        unwind::discard_after_panic(previous);
        Ok(())
    }

    fn render_response(&self, reason: Interruption) -> Response {
        let failure = match reason {
            Interruption::Cancelled => HttpFailure::Cancelled,
            Interruption::DeadlineExceeded => HttpFailure::DeadlineExceeded,
        };
        self.rendering.render(failure)
    }
}

/// Validated duration budget bounding handler execution through response construction (not body
/// streaming), reusable across [`RequestPolicy::new`] calls.
///
/// ```
/// use batter_core::lifecycle::ShutdownHandle;
/// use batter_axum::{RequestPolicy, ResponseConstructionBudget};
/// use std::time::Duration;
///
/// let budget = ResponseConstructionBudget::new(Duration::from_secs(2))?;
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let policy = RequestPolicy::new(control.operation_admission(), budget);
/// # let _ = policy;
/// # Ok::<(), batter_core::ConfigurationError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResponseConstructionBudget(Duration);

impl ResponseConstructionBudget {
    /// Validate a positive duration that Tokio can represent as a deadline.
    pub fn new(budget: Duration) -> Result<Self, ConfigurationError> {
        const FIELD: &str = "HTTP request budget";
        if budget.is_zero() {
            return Err(ConfigurationError::Zero(FIELD));
        }
        if budget > Duration::from_secs(365 * 24 * 60 * 60)
            || Instant::now().checked_add(budget).is_none()
        {
            return Err(ConfigurationError::TooLarge(FIELD));
        }
        Ok(Self(budget))
    }

    /// Return the validated duration for diagnostics or native handoff.
    pub const fn get(self) -> Duration {
        self.0
    }
}

impl RequestPolicy {
    /// Use a validated fixed server-side budget. No client deadline is trusted.
    ///
    /// ```compile_fail,E0308
    /// use batter_core::lifecycle::ShutdownHandle;
    /// use batter_axum::RequestPolicy;
    /// use std::time::Duration;
    ///
    /// fn cannot_build_from_raw(handle: ShutdownHandle, budget: Duration) {
    ///     let policy = RequestPolicy::new(handle.operation_admission(), budget);
    /// }
    /// ```
    ///
    /// Root shutdown control cannot be retained by request policy:
    ///
    /// ```compile_fail,E0308
    /// use batter_core::lifecycle::ShutdownHandle;
    /// use batter_axum::{RequestPolicy, ResponseConstructionBudget};
    ///
    /// fn cannot_retain_control(handle: ShutdownHandle, budget: ResponseConstructionBudget) {
    ///     let policy = RequestPolicy::new(handle, budget);
    /// }
    /// ```
    pub fn new(admission: OperationAdmission, budget: ResponseConstructionBudget) -> Self {
        Self {
            admission,
            budget: budget.0,
            failure_renderer: None,
            acknowledges: None,
        }
    }

    /// Preserve a ready response of ordinary admission that `acknowledges(method, route, response)`
    /// accepts as a confirmed write. It also sees refusals, so check the status. Decline routes using
    /// `into_streaming_response`: their late body never starts, which leaves an empty reply.
    ///
    /// # Panics
    /// A panic in the rule is caught, not propagated: that response counts as unacknowledged.
    pub fn with_acknowledged_responses<F>(mut self, acknowledges: F) -> Self
    where
        F: Fn(&Method, Option<&MatchedPath>, &Response) -> bool + Send + Sync + 'static,
    {
        self.acknowledges = Some(Arc::new(acknowledges));
        self
    }

    /// Render infrastructure failures with a non-blocking callback instead of built-in Problem JSON.
    /// Receives entry request parts (excluding private records in [`InProcessClient::request`] and
    /// handler changes to extensions); caller owns the returned status, headers, and safe body.
    pub fn with_failure_renderer<F>(mut self, renderer: F) -> Self
    where
        F: Fn(HttpFailure, &Parts) -> Response + Send + Sync + 'static,
    {
        self.failure_renderer = Some(Arc::new(move |failure, parts| {
            PolicyResponse::new(renderer(failure, parts))
        }));
        self
    }

    /// Use the `{code, message, request_id}` JSON envelope (replaces any prior renderer; overridden
    /// by later [`Self::with_failure_renderer`]). Install [`low_level::operational_http`] outside
    /// admission to populate `request_id` (`null` if absent).
    pub fn with_infrastructure_json(self) -> Self {
        self.with_failure_renderer(|failure, parts| {
            render_infrastructure_failure(failure, parts.extensions.get::<CorrelationId>())
        })
    }

    fn render_failure(&self, failure: HttpFailure, parts: &Parts) -> Response {
        FailureRendering::from_policy(self, parts).render(failure)
    }
}

/// Sanitized infrastructure failures. Domain-to-HTTP mappings remain app-owned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpFailure {
    /// Not ready or draining.
    Unavailable,
    /// Process forced cancellation interrupted admitted work.
    Cancelled,
    /// The server's execution budget was exhausted.
    DeadlineExceeded,
    /// A concurrency/admission boundary rejected this request.
    Overloaded,
    /// An unexpected internal problem with no safe client detail.
    Internal,
}

impl HttpFailure {
    /// Default transport status; applications may choose their own mapping.
    pub const fn status(self) -> StatusCode {
        match self {
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// Stable, sanitized failure classification, independent of the response body.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "service_unavailable",
            Self::Cancelled => "operation_cancelled",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Overloaded => "overloaded",
            Self::Internal => "internal_error",
        }
    }
}

#[derive(Serialize)]
struct ProblemBody {
    #[serde(rename = "type")]
    problem_type: &'static str,
    title: &'static str,
    status: u16,
    code: &'static str,
}

impl IntoResponse for HttpFailure {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = ProblemBody {
            problem_type: "about:blank",
            title: status.canonical_reason().unwrap_or("Error"),
            status: status.as_u16(),
            code: self.code(),
        };
        (
            status,
            [
                (header::CONTENT_TYPE, "application/problem+json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Json(body),
        )
            .into_response()
    }
}

type Callback = Box<dyn FnOnce(&Response) + Send>;

struct Observer {
    dispatch: tracing::Dispatch,
    callback: Option<Callback>,
}

impl Observer {
    fn finish(&mut self, response: Option<&Response>) {
        let Some(callback) = self.callback.take() else {
            return;
        };
        // A captured span's registry closes its parent through the current dispatcher.
        let _guard = unwind::teardown_dispatch(&self.dispatch);
        unwind::isolate(move || match response {
            Some(response) => callback(response),
            None => drop(callback),
        });
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.finish(None);
        // Restore the previous default before releasing the last subscriber reference.
        let dispatch = std::mem::replace(&mut self.dispatch, tracing::Dispatch::none());
        unwind::discard_after_panic(dispatch);
    }
}

#[derive(Default)]
enum ObserverSlot {
    #[default]
    Vacant,
    Registered(Observer),
    Closed,
}

#[derive(Default)]
struct Completion {
    observer: Mutex<ObserverSlot>,
}

// A responder can hold an upgraded Arc across observer teardown. Only the
// admission future owns the right to close registration.
struct CompletionGuard(Option<Arc<Completion>>);

impl CompletionGuard {
    fn start() -> (Self, Weak<Completion>) {
        let completion = Arc::default();
        let registration = Arc::downgrade(&completion);
        (Self(Some(completion)), registration)
    }

    fn notify(mut self, response: &Response) {
        self.finish(Some(response));
    }

    fn finish(&mut self, response: Option<&Response>) {
        let Some(completion) = self.0.take() else {
            return;
        };
        let observer = std::mem::replace(&mut *lock(&completion.observer), ObserverSlot::Closed);
        if let ObserverSlot::Registered(mut observer) = observer {
            observer.finish(response);
        }
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        self.finish(None);
    }
}
