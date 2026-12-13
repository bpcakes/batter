use crate::{
    CorrelationId, HttpFailure, RequestInterruptionResponder, correlation,
    observation::ObservationState, streaming::BodyStart,
};
use axum::{
    extract::{FromRequestParts, Request},
    http::{Extensions, request::Parts},
    response::{IntoResponse, Response},
};
use batter_core::{
    lifecycle::{ShutdownSignal, low_level::OperationContinuation},
    operation::{OperationContext, OperationOwner, RootDeadline},
};
use std::{error::Error, fmt};

#[derive(Clone)]
pub(crate) struct Admission {
    context: OperationContext,
    correlation_id: CorrelationId,
    interruption: RequestInterruptionResponder,
    pub(crate) start: BodyStart,
    pub(crate) shutdown: ShutdownSignal,
    pub(crate) observation: Option<ObservationState>,
    pub(crate) dispatch: tracing::dispatcher::WeakDispatch,
}

pub(crate) fn recorded_under(extensions: &Extensions) -> Option<CorrelationId> {
    correlation::server_correlation(extensions)
}

pub(crate) fn record(
    request: &mut Request,
    context: OperationContext,
    interruption: RequestInterruptionResponder,
    recorded: Option<(CorrelationId, OperationContinuation)>,
) {
    request.extensions_mut().remove::<Admission>();
    let Some((correlation_id, continuation)) = recorded else {
        return;
    };
    let observation = request.extensions().get::<ObservationState>().cloned();
    let shutdown = continuation.signal();
    let start = BodyStart::new(request, continuation);
    request.extensions_mut().insert(Admission {
        context,
        correlation_id,
        interruption,
        start,
        shutdown,
        observation,
        dispatch: tracing::dispatcher::get_default(tracing::Dispatch::downgrade),
    });
}

/// Extracts an admitted request's operation context, correlation, and interruption
/// responder as one private, non-`Clone` record from [`HttpBoundary`](crate::HttpBoundary).
/// Outside admission (or `request_admission` without `operational_http`), rejects with
/// [`AdmittedRequestRejection`] instead of reading mutable request extensions.
///
/// ```
/// use axum::{
///     response::{IntoResponse, Response},
///     routing::get,
/// };
/// use batter_axum::{AdmittedRequest, GuardedRouter};
/// use batter_core::operation::OperationError;
/// use std::{convert::Infallible, time::Duration};
///
/// async fn work(admitted: AdmittedRequest) -> Response {
///     let request_id = admitted.correlation_id().to_string();
///     match admitted
///         .context()
///         .run("demo.read", |_scope| async {
///             tokio::time::sleep(Duration::from_millis(5)).await;
///             Ok::<_, Infallible>("ok")
///         })
///         .await
///     {
///         Ok(body) => ([("x-demo-request", request_id)], body).into_response(),
///         // The admission policy's own envelope, as for its other failures.
///         Err(OperationError::Interrupted(reason)) => {
///             admitted.interruption_responder().render(reason)
///         }
///         Err(OperationError::Failed(never)) => match never {},
///     }
/// }
///
/// let guarded: GuardedRouter = GuardedRouter::new().route("/work", get(work));
/// # let _ = guarded;
/// ```
///
/// ```compile_fail,E0423
/// use batter_axum::AdmittedRequest;
///
/// // The constructor itself is private, so it cannot even be named; with a
/// // public field this line would compile.
/// let _forge = AdmittedRequest;
/// ```
///
/// ```compile_fail,E0277
/// use axum::extract::Request;
/// use batter_axum::AdmittedRequest;
///
/// fn transplant(admitted: AdmittedRequest, mut request: Request) {
///     request.extensions_mut().insert(admitted);
/// }
/// ```
pub struct AdmittedRequest(Admission);

impl AdmittedRequest {
    /// Returns the request's operation context (response deadline and cancellation).
    /// Cancelled on handler return; use [`Self::into_streaming_response`] for streaming bodies.
    pub fn context(&self) -> &OperationContext {
        &self.0.context
    }

    /// Returns the server-generated correlation ID (`x-request-id` and completion event).
    /// Identifies related work without granting authority; clone to retain beyond the request.
    pub fn correlation_id(&self) -> &CorrelationId {
        &self.0.correlation_id
    }

    /// Returns the responder that renders cancellation or deadline expiry under admission policy.
    pub fn interruption_responder(&self) -> &RequestInterruptionResponder {
        &self.0.interruption
    }
}

impl AdmittedRequest {
    pub(crate) fn into_admission(self) -> Admission {
        self.0
    }
}

impl Admission {
    pub(crate) fn correlation_id(&self) -> &CorrelationId {
        &self.correlation_id
    }

    pub(crate) fn start_continuation(&self, deadline: RootDeadline) -> Option<OperationOwner> {
        let continuation = self.start.take_continuation();
        self.context.check().ok()?;
        continuation?.try_start(deadline)
    }
}

impl fmt::Debug for AdmittedRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AdmittedRequest")
            .field("context", &self.0.context)
            .field("correlation_id", &self.0.correlation_id)
            .finish_non_exhaustive()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AdmittedRequest {
    type Rejection = AdmittedRequestRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Admission>()
            .cloned()
            .map(Self)
            .ok_or(AdmittedRequestRejection { _private: () })
    }
}

/// Sanitized 500 rejection when [`AdmittedRequest`] is extracted outside admission.
/// Answers like [`HttpFailure::Internal`] without naming internal types or request fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmittedRequestRejection {
    _private: (),
}

impl fmt::Display for AdmittedRequestRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("request was not admitted inside server correlation")
    }
}

impl Error for AdmittedRequestRejection {}

impl IntoResponse for AdmittedRequestRejection {
    fn into_response(self) -> Response {
        HttpFailure::Internal.into_response()
    }
}
