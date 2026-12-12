//! Axum HTTP observation, request admission, and browser transport boundaries for Batter.
//! The workspace targets Unix backends. Windows is unsupported and not planned.
//!
//! Admission bounds obtaining a response, NOT streaming its body or a WebSocket
//! session. A body that outlives its handler gets its own lifetime from
//! [`AdmittedRequest::into_streaming_response`]. Nothing here detects
//! disconnects that the transport does not surface by dropping the handler
//! future or the body. Request bodies, proxy trust and auth remain
//! application-owned. Trusted request correlation is explicitly opt-in. The
//! [`browser`] module supplies validated cookie/header mechanics without an
//! account, session, authorization, CORS, or CSRF-token model; a group's
//! [`BrowserPolicy`] decides whether its requests may present cookies through
//! [`browser::BrowserCredentials`].
//!
//! [`HttpBoundary`] is the canonical composition: it keeps probes outside
//! admission and installs correlation with the single HTTP observer outermost,
//! so the layer order is library-owned. For a probes-only server with no
//! guarded routes (such as a worker health and diagnostics server),
//! [`ProbeBoundary`] builds the same sealed [`AssembledHttp`] without a
//! [`RequestPolicy`] or [`GuardedRouter`]. Named [`RouteGroup`]s give sets of
//! guarded routes their own [`RequestPolicy`] and optional [`BrowserPolicy`]
//! inside that same fixed order. A router built by another router builder joins
//! through [`GuardedRouter::from_router`] and serves only its declared routes. Only the outermost observer emits a
//! completion event; nested Batter middleware contributes adapter facts to
//! that observer's shared retained state. Guarded handlers extract the admitted
//! request's context, correlation and interruption responder as one
//! [`AdmittedRequest`]. Assembly is sealed: the result is consumed into
//! protected serving or into an opaque [`InProcessClient`], never back into a
//! [`Router`](axum::Router). The individual middlewares and registration
//! helpers remain available under [`low_level`] for compositions the boundary
//! cannot express, and document the ordering they leave with the caller.

#![forbid(unsafe_code)]

mod admitted;
mod boundary;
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
    AssembledHttp, BoundaryAssemblyError, BrowserPolicy, GateView, Gated, GroupGate, GroupPolicy,
    GuardedRouter, HttpBoundary, InProcessClient, InProcessRefusal, MutationCheckWaiver,
    ProbeBoundary, ProbePath, ProbePathError, ProbeRegistrationError, RouteGroup, RouteGroupError,
    RouteInventory, RouteInventoryError,
};
pub use correlation::{CorrelationId, render_infrastructure_failure};
pub use readiness::{
    ReadinessDecision, ReadinessPolicy, default_readiness_level, readiness_status,
};
pub use streaming::{BodyBudget, BodyScope};

use axum::{
    Json,
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use batter_core::{ConfigurationError, lifecycle::OperationAdmission, operation::Interruption};
use rendering::{PolicyResponse, RendererParts};
use serde::Serialize;
use std::{sync::Arc, time::Duration};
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

/// Application-selected HTTP completion-event level, carried in response extensions.
///
/// [`HttpBoundary`] and [`low_level::operational_http`] read this from the
/// response returned by their inner middleware. Without it, 5xx responses emit WARN and other responses
/// emit INFO. A future dropped before a response still emits WARN. This changes
/// only event severity: actual status, HTTP outcome, sanitized fields and the
/// number of events stay unchanged. A disabled group gate replaces a renderer's
/// override with its own configured level (INFO by default; see [`GroupGate`]).
/// The `batter.http` span remains at INFO.
/// Completion events carry their own sanitized HTTP fields even if that span is
/// disabled. Correlation supplied by application spans still depends on those spans.
/// Subscriber filtering still controls delivery, including DEBUG/TRACE visibility.
///
/// Set this explicitly in a handler, failure renderer, or middleware **inside**
/// observation. The extension is retained on the response and is not an HTTP
/// header. Request extensions, client headers and route names do not select levels.
/// Middleware replacing a response or its status must retain, replace or remove
/// this extension to match its policy. The empty-body liveness probe sets no
/// override, rendered liveness removes one, and readiness probes set their
/// policy's severity.
/// Only the outermost observer emits a completion event, so it reads the
/// override retained on the response it actually returns.
///
/// For an application-identified expected readiness failure, retain 503 and
/// `http_outcome="server_error"` while selecting INFO. Alerts based on status/outcome
/// still need application-owned probe filtering.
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

/// Application-selected request deadline and lifecycle gate.
///
/// Configuration methods take and return the policy by value, so a discarded
/// result would silently keep the previous configuration:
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
}

/// Renders an interruption using the request's admission policy and original metadata.
///
/// [`low_level::request_admission`] creates this opaque capability for each admitted
/// request. Handlers and application layers take it from
/// [`AdmittedRequest::interruption_responder`] when their own operation observes
/// cancellation or deadline expiry before the outer admission operation is
/// polled again; Batter's nested adapters read the same value from the request
/// extensions. The application cannot construct one with a different request
/// or policy. Its metadata excludes every private request record that
/// [`InProcessClient::request`] lists, so redispatch cannot mutate the original
/// observer, admit the new request or present gate or cookie decisions under
/// the original request's policy.
/// Public correlation and application extensions remain available.
/// The final responder sharing a custom renderer’s request metadata releases
/// that metadata under the dispatcher captured with it. If that dispatcher
/// has expired or tracing already has its dispatcher slot borrowed, the
/// release runs in the current context.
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
pub struct RequestInterruptionResponder(FailureRendering);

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
    fn from_policy(policy: &RequestPolicy, original_parts: &Parts) -> Self {
        Self(FailureRendering::from_policy(policy, original_parts))
    }

    /// Render cancellation or deadline expiry with the admission policy's envelope.
    ///
    /// The custom renderer receives the original request metadata captured
    /// before inner adapter extensions were inserted, without any private
    /// request record that [`InProcessClient::request`] lists.
    /// Returning this response through admission also records `reason` as the
    /// response-construction operation's outcome, preserving the rendered body,
    /// headers and status. Rendering and discarding it changes no outcome.
    pub fn render(&self, reason: Interruption) -> Response {
        let mut response = self.render_response(reason);
        response
            .extensions_mut()
            .insert(RenderedInterruption(reason));
        response
    }

    fn render_response(&self, reason: Interruption) -> Response {
        let failure = match reason {
            Interruption::Cancelled => HttpFailure::Cancelled,
            Interruption::DeadlineExceeded => HttpFailure::DeadlineExceeded,
        };
        self.0.render(failure)
    }
}

/// A validated budget for constructing an HTTP response.
///
/// This bounds the handler future through response construction, not response
/// body streaming. The checked value can be retained in application settings and
/// later handed to [`RequestPolicy::new`] without another fallible step.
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
        }
    }

    /// Render infrastructure failures in the application's existing wire format.
    ///
    /// The callback receives a snapshot of the original request parts at entry
    /// to this middleware, including application extensions but excluding
    /// every private request record that [`InProcessClient::request`] lists.
    /// Redispatching cloned metadata
    /// creates independent observation and correlation under an operational
    /// wrapper and is admitted only by admission of its own. Install trusted
    /// correlation/identity extensions in an outer layer before this boundary;
    /// Batter does not authenticate header values or log these parts. Handler
    /// changes to extensions are not included. The callback owns its response
    /// status, safe body, and headers, and must not block the runtime thread.
    /// Without a callback, failures use the built-in Problem JSON response.
    pub fn with_failure_renderer<F>(mut self, renderer: F) -> Self
    where
        F: Fn(HttpFailure, &Parts) -> Response + Send + Sync + 'static,
    {
        self.failure_renderer = Some(Arc::new(move |failure, parts| {
            PolicyResponse::new(renderer(failure, parts))
        }));
        self
    }

    /// Opt into the standard code/message/request_id JSON envelope.
    ///
    /// Install [`low_level::operational_http`] outside admission to supply the server ID.
    /// If absent, request_id is null; untrusted headers are never used as fallback.
    /// This replaces any previously configured renderer. Calling
    /// [`Self::with_failure_renderer`] afterward selects the custom renderer instead.
    /// See the runnable `http_service` example for the complete composition.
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
    /// A route group's gate disabled this request.
    ///
    /// This is a permanent, unconditional batter-axum contract. It survives
    /// withdrawal of the gate seam that first produces it. The default is 503
    /// with code `disabled`; application renderers still own the actual status.
    ///
    /// Migration: exhaustive `HttpFailure` matches must add `HttpFailure::Disabled`;
    /// wildcard matches should handle it explicitly when intentional disablement
    /// differs from other infrastructure failures. No deprecated shim can make
    /// the former variant set represent this new state.
    Disabled,
    /// An unexpected internal problem with no safe client detail.
    Internal,
}

impl HttpFailure {
    /// Default transport status; applications may choose their own mapping.
    pub const fn status(self) -> StatusCode {
        match self {
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Unavailable | Self::Cancelled | Self::DeadlineExceeded | Self::Overloaded => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Disabled => StatusCode::SERVICE_UNAVAILABLE,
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
            Self::Disabled => "disabled",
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
