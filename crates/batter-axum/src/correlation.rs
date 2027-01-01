#[cfg(test)]
mod tests;

use crate::{
    HttpFailure,
    observation::{ObservationState, observe_response},
};
use axum::{
    Json,
    extract::Request,
    http::{Extensions, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use batter_core::telemetry::with_current_dispatch;
use serde::Serialize;
use tower_http::request_id::{MakeRequestId, MakeRequestUuid, RequestId};
use tracing::Instrument;

#[derive(Clone)]
struct OperationalScope(CorrelationId);

macro_rules! private_records {
    ($($record:ty),+ $(,)?) => {
        pub(crate) fn renderer_parts(mut parts: Parts) -> Parts {
            $(parts.extensions.remove::<$record>();)+
            parts
        }

        pub(crate) fn carries_private_record(extensions: &Extensions) -> bool {
            $(extensions.get::<$record>().is_some())||+
        }

        #[cfg(test)]
        pub(crate) fn private_record_names() -> Vec<&'static str> {
            vec![$(std::any::type_name::<$record>()),+]
        }

        #[cfg(test)]
        pub(crate) fn private_records_present(extensions: &Extensions) -> Vec<&'static str> {
            let mut present = Vec::new();
            $(
                if extensions.get::<$record>().is_some() {
                    present.push(std::any::type_name::<$record>());
                }
            )+
            present
        }
    };
}

private_records!(
    crate::quota_observation::QuotaObservation,
    ObservationState,
    OperationalScope,
    crate::admitted::Admission,
    crate::browser::CredentialAccess,
);

pub(crate) fn server_correlation(extensions: &Extensions) -> Option<CorrelationId> {
    extensions
        .get::<OperationalScope>()
        .map(|scope| scope.0.clone())
}

/// Server-generated UUID correlation ID inserted by [`operational_http`], never parsed from
/// inbound headers or granting auth; read via `AdmittedRequest::correlation_id`.
#[derive(Clone, Debug)]
pub struct CorrelationId(RequestId);

impl CorrelationId {
    /// Generated ASCII UUID for explicit metadata propagation or safe rendering.
    pub fn as_str(&self) -> &str {
        self.0
            .header_value()
            .to_str()
            .expect("generated ASCII UUID")
    }
}

impl std::fmt::Display for CorrelationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Apply server correlation and emit one HTTP completion event per request. Must wrap all routes,
/// probes, fallbacks, and [`crate::low_level::request_admission`] outermost; replaces inbound
/// `x-request-id` and `RequestId`/`CorrelationId` extensions with a fresh [`CorrelationId`].
///
/// ```
/// use axum::{Extension, Router, middleware, routing::get};
/// use batter_axum::{CorrelationId, low_level::operational_http};
/// let app: Router = Router::new()
///     .route("/", get(|Extension(id): Extension<CorrelationId>| async move {
///         id.as_str().to_owned()
///     }))
///     .layer(middleware::from_fn(operational_http));
/// ```
pub async fn operational_http(request: Request, next: Next) -> Response {
    operational_http_inner(request, next, QuotaRecording::Disabled).await
}

/// Enable one retained [`crate::quota_observation::QuotaRecorder`] record on the outermost HTTP
/// completion event, retaining facts even if futures drop. Installs no auth, admission, or
/// quota backend; apply with the same ordering as `operational_http`.
///
/// ```
/// use axum::{Router, middleware, routing::get};
/// use batter_axum::low_level::operational_http_with_quota;
/// let app: Router = Router::new().route("/live", get(|| async { "live" }))
///     .layer(middleware::from_fn(operational_http_with_quota));
/// ```
pub async fn operational_http_with_quota(request: Request, next: Next) -> Response {
    operational_http_inner(request, next, QuotaRecording::Enabled).await
}

async fn operational_http_inner(
    mut request: Request,
    next: Next,
    quota: QuotaRecording,
) -> Response {
    let quota = quota == QuotaRecording::Enabled;
    with_current_dispatch(async move {
        let observation = request.extensions().get::<ObservationState>().cloned();
        if quota {
            let quota = crate::quota_observation::QuotaObservation::default();
            if let Some(observation) = &observation {
                observation.replace_quota(quota.clone());
            }
            request.extensions_mut().insert(quota);
        }
        if request.extensions().get::<OperationalScope>().is_some() {
            return next.run(request).await;
        }
        if !quota {
            // At the first operational boundary, discard an extension supplied
            // outside Batter. Nested wrappers returned above and preserve the
            // shared record installed by an outer quota wrapper.
            request
                .extensions_mut()
                .remove::<crate::quota_observation::QuotaObservation>();
        }
        request.headers_mut().remove("x-request-id");
        request.extensions_mut().remove::<RequestId>();
        request.extensions_mut().remove::<CorrelationId>();
        let id = CorrelationId(
            MakeRequestUuid
                .make_request_id(&request)
                .expect("UUID generator always returns an ID"),
        );
        request
            .headers_mut()
            .insert("x-request-id", id.0.header_value().clone());
        request.extensions_mut().insert(id.0.clone());
        request.extensions_mut().insert(id.clone());
        request
            .extensions_mut()
            .insert(OperationalScope(id.clone()));
        if let Some(observation) = &observation {
            observation.replace_correlation(id.clone());
        }
        let span =
            tracing::info_span!(target: "batter::request", "batter.request", request_id = %id);
        // A transport refusal must be observed and correlated as the
        // response actually sent, before the completion event is emitted.
        let policy = request
            .extensions_mut()
            .remove::<crate::serving::closing::NoUpgrade>();
        let run = |request| async move {
            match policy {
                Some(policy) if policy.offered() => crate::serving::closing::NoUpgrade::refusal(),
                Some(policy) => policy.enforce(next.run(request).await),
                None => next.run(request).await,
            }
        };
        let mut response = if observation.is_some() {
            run(request).instrument(span).await
        } else {
            observe_response(request, run).instrument(span).await
        };
        response
            .headers_mut()
            .insert("x-request-id", id.0.into_header_value());
        response
    })
    .await
}

#[derive(Serialize)]
struct InfrastructureBody<'a> {
    code: &'static str,
    message: &'static str,
    request_id: Option<&'a str>,
}

/// Render `{code, message, request_id}` JSON with `Cache-Control: no-store` and
/// [`HttpFailure::status`], using [`HttpFailure::code`] and `null` when `id` is `None`.
pub fn render_infrastructure_failure(failure: HttpFailure, id: Option<&CorrelationId>) -> Response {
    let message = match failure {
        HttpFailure::Unavailable => "The service is unavailable",
        HttpFailure::Cancelled => "The operation was cancelled",
        HttpFailure::DeadlineExceeded => "The operation exceeded its time budget",
        HttpFailure::Overloaded => "The service is at capacity",
        HttpFailure::Internal => "An internal error occurred",
    };
    (
        failure.status(),
        [(header::CACHE_CONTROL, "no-store")],
        Json(InfrastructureBody {
            code: failure.code(),
            message,
            request_id: id.map(CorrelationId::as_str),
        }),
    )
        .into_response()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum QuotaRecording {
    Enabled,
    Disabled,
}
