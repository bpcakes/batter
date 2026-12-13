//! Authenticated Axum routes for delivery submission and reconciliation.

use crate::{
    auth::{AuthenticationError, BearerAuthenticator},
    config::PreparedHttp,
    delivery::{
        Delivery, DeliveryService, OwnerId, QueryError, SubmitDelivery, SubmitDisposition,
        SubmitError, SubmitRejection, SubmitResult, UncertainSubmission,
    },
    request::{TrustedRequestMetadata, install_trusted_request_metadata},
};
use axum::{
    Extension, Json,
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use batter::axum::{
    AdmittedRequest, AssembledHttp, BoundaryAssemblyError, GuardedRouter, HttpBoundary,
    HttpFailure, InProcessClient, ProbePath, ReadinessPolicy, RequestPolicy,
    render_infrastructure_failure,
};
use batter::{
    RegistrationError,
    admission::{Admission, AdmissionError, Bulkhead, BulkheadCapacity, BulkheadError},
    health::HealthReader,
    lifecycle::{LifecycleStatus, OperationAdmission},
    operation::{Interruption, OperationContext, OperationError},
    registration::RegistrationTarget,
};
use runledger_postgres::RunledgerDatabase;
use serde::Serialize;
use std::{net::SocketAddr, time::Duration};
use tokio::net::TcpListener;
use uuid::Uuid;

const REQUEST_BODY_MAX_BYTES: usize = crate::delivery::PAYLOAD_MAX_BYTES + 2 * 1024;
const RESPONSE_RESERVE_MAX: Duration = Duration::from_millis(25);

#[derive(Clone)]
struct AppState {
    deliveries: DeliveryService,
    database: Bulkhead,
}

/// Failure to assemble or register the reference HTTP server.
/// Contains only sanitized library errors without request, credential, or config data.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HttpRegistrationError {
    /// The fixed business routes could not be combined with the probes.
    #[error(transparent)]
    Assembly(#[from] BoundaryAssemblyError),
    /// Protected registration rejected the assembled server.
    #[error(transparent)]
    Registration(#[from] RegistrationError),
}

/// Assemble and register the canonical production HTTP router with
/// [`axum::extract::ConnectInfo`]. Applies [`HttpBoundary`] probes, lifecycle admission,
/// deadline, [`TrustedRequestMetadata`], and bearer auth using [`PreparedHttp`].
///
/// ```no_run
/// use batter::{
///     health::HealthReader,
///     lifecycle::ShutdownHandle,
///     registration::RegistrationTarget,
/// };
/// use batter_example_reference_service::{
///     config::PreparedHttp,
///     http::{HttpRegistrationError, register_in},
/// };
/// use runledger_postgres::RunledgerDatabase;
/// use tokio::net::TcpListener;
///
/// async fn register<E: Send + Sync + 'static, T: RegistrationTarget + ?Sized>(
///     target: &mut T,
///     prepared: PreparedHttp,
///     control: ShutdownHandle,
///     pool: RunledgerDatabase,
///     health: HealthReader<E>,
///     listener: TcpListener,
/// ) -> Result<(), HttpRegistrationError> {
///     register_in(
///         target,
///         listener,
///         prepared,
///         control.status(),
///         control.operation_admission(),
///         pool,
///         health,
///     )
///     .await
/// }
/// ```
pub async fn register_in<E, T>(
    target: &mut T,
    listener: TcpListener,
    prepared: PreparedHttp,
    lifecycle: LifecycleStatus,
    admission: OperationAdmission,
    pool: RunledgerDatabase,
    health: HealthReader<E>,
) -> Result<(), HttpRegistrationError>
where
    E: Send + Sync + 'static,
    T: RegistrationTarget + ?Sized,
{
    let assembled = assemble(prepared, lifecycle, admission, pool, health).await?;
    assembled.register_with_connect_info_in(target, "http", listener)?;
    Ok(())
}

/// In-process test client that enforces an explicitly supplied synthetic peer per request.
/// Hides [`InProcessClient`] and [`Router`](axum::Router); use [`register_in`] for serving.
///
/// ```compile_fail,E0308
/// use batter_example_reference_service::http::InProcessRequestClient;
///
/// fn cannot_become_a_production_router(client: InProcessRequestClient) {
///     let _: axum::Router = client;
/// }
/// ```
///
/// ```compile_fail,E0616
/// use batter_example_reference_service::http::InProcessRequestClient;
///
/// fn cannot_take_the_adapter_client(client: InProcessRequestClient) {
///     let _ = client.application;
/// }
/// ```
#[derive(Clone)]
pub struct InProcessRequestClient {
    application: InProcessClient,
}

impl InProcessRequestClient {
    /// Execute one in-process request with a synthetic peer (production uses [`register_in`]).
    /// Replaces `ConnectInfo<SocketAddr>` and refuses requests with cloned dispatch extensions
    /// (`batter::axum::InProcessRefusal`).
    pub async fn request(&self, mut request: Request<Body>, peer: SocketAddr) -> Response {
        request
            .extensions_mut()
            .insert(ConnectInfo::<SocketAddr>(peer));
        self.application.request(request).await
    }
}

/// Build a non-servable test client with the same [`HttpBoundary`] gates as [`register_in`].
/// Each [`InProcessRequestClient::request`] call requires a synthetic peer; production must
/// use [`register_in`].
///
/// ```
/// use batter::{axum::BoundaryAssemblyError, health::HealthReader, lifecycle::ShutdownHandle};
/// use batter_example_reference_service::{
///     config::PreparedHttp,
///     http::{InProcessRequestClient, in_process_client},
/// };
/// use runledger_postgres::RunledgerDatabase;
///
/// async fn can_issue_test_requests(
///     prepared: PreparedHttp,
///     control: ShutdownHandle,
///     pool: RunledgerDatabase,
///     health: HealthReader<()>,
/// ) -> Result<InProcessRequestClient, BoundaryAssemblyError> {
///     in_process_client(
///         prepared,
///         control.status(),
///         control.operation_admission(),
///         pool,
///         health,
///     )
///     .await
/// }
/// ```
///
/// ```compile_fail,E0308
/// use batter::{health::HealthReader, lifecycle::ShutdownHandle};
/// use batter_example_reference_service::{config::PreparedMaintenance, http::in_process_client};
/// use runledger_postgres::RunledgerDatabase;
///
/// async fn cannot_route(
///     prepared: PreparedMaintenance,
///     control: ShutdownHandle,
///     pool: RunledgerDatabase,
///     health: HealthReader<()>,
/// ) {
///     let application = in_process_client(
///         prepared,
///         control.status(),
///         control.operation_admission(),
///         pool,
///         health,
///     )
///     .await;
/// }
/// ```
pub async fn in_process_client<E: Send + Sync + 'static>(
    prepared: PreparedHttp,
    lifecycle: LifecycleStatus,
    admission: OperationAdmission,
    pool: RunledgerDatabase,
    health: HealthReader<E>,
) -> Result<InProcessRequestClient, BoundaryAssemblyError> {
    let assembled = assemble(prepared, lifecycle, admission, pool, health).await?;
    Ok(InProcessRequestClient {
        application: assembled.in_process(),
    })
}

async fn assemble<E: Send + Sync + 'static>(
    prepared: PreparedHttp,
    lifecycle: LifecycleStatus,
    admission: OperationAdmission,
    pool: RunledgerDatabase,
    health: HealthReader<E>,
) -> Result<AssembledHttp, BoundaryAssemblyError> {
    let routes = delivery_routes(pool, prepared.bulkhead_capacity);
    assemble_routes(
        routes,
        prepared,
        admission,
        ReadinessPolicy::new(lifecycle, health),
    )
    .await
}

fn delivery_routes(pool: RunledgerDatabase, bulkhead_capacity: BulkheadCapacity) -> GuardedRouter {
    GuardedRouter::new()
        .route("/records/{record_id}/deliveries", post(submit_delivery))
        .route("/deliveries/{delivery_id}", get(get_delivery))
        .route(
            "/delivery-commands/{idempotency_key}",
            get(get_delivery_by_key),
        )
        .with_state(AppState {
            deliveries: DeliveryService::new(pool),
            database: Bulkhead::new(bulkhead_capacity),
        })
}

async fn assemble_routes<E: Send + Sync + 'static>(
    routes: GuardedRouter,
    prepared: PreparedHttp,
    admission: OperationAdmission,
    readiness: ReadinessPolicy<E>,
) -> Result<AssembledHttp, BoundaryAssemblyError> {
    let policy = RequestPolicy::new(admission, prepared.request_budget).with_infrastructure_json();
    let guarded = routes
        .layer(DefaultBodyLimit::max(REQUEST_BODY_MAX_BYTES))
        .route_layer(middleware::from_fn_with_state(
            prepared.authenticator,
            authenticate,
        ))
        .route_layer(middleware::from_fn_with_state(
            prepared.trusted_peer_policy,
            install_trusted_request_metadata,
        ))
        .fallback(|| async { StatusCode::NOT_FOUND });
    HttpBoundary::new(policy)
        .with_liveness(ProbePath::new("/live").expect("static liveness path is valid"))
        .expect("liveness path is unique")
        .with_readiness(
            ProbePath::new("/ready").expect("static readiness path is valid"),
            readiness,
        )
        .expect("readiness path is unique")
        .assemble(guarded)
        .await
}

async fn authenticate(
    State(authenticator): State<BearerAuthenticator>,
    admitted: AdmittedRequest,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    request.extensions_mut().remove::<OwnerId>();
    let Some(metadata) = request
        .extensions()
        .get::<TrustedRequestMetadata>()
        .cloned()
    else {
        return render_infrastructure_failure(
            HttpFailure::Internal,
            Some(admitted.correlation_id()),
        );
    };
    match authenticator.authenticate(request.headers().get(header::AUTHORIZATION)) {
        Ok(owner) => {
            request.extensions_mut().insert(owner);
            next.run(request).await
        }
        Err(error) => authentication_failure(error, &metadata),
    }
}

#[derive(Serialize)]
struct Problem<'a> {
    code: &'static str,
    message: &'static str,
    request_id: &'a str,
}

fn problem(
    status: StatusCode,
    code: &'static str,
    message: &'static str,
    metadata: &TrustedRequestMetadata,
) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/problem+json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Json(Problem {
            code,
            message,
            request_id: metadata.correlation_id().as_str(),
        }),
    )
        .into_response()
}

fn authentication_failure(
    _error: AuthenticationError,
    metadata: &TrustedRequestMetadata,
) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::WWW_AUTHENTICATE, "Bearer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Json(Problem {
            code: "authentication_required",
            message: "valid authentication is required",
            request_id: metadata.correlation_id().as_str(),
        }),
    )
        .into_response()
}

async fn submit_delivery(
    State(state): State<AppState>,
    Extension(owner): Extension<OwnerId>,
    Extension(metadata): Extension<TrustedRequestMetadata>,
    admitted: AdmittedRequest,
    Path(record_id): Path<Uuid>,
    Json(request): Json<SubmitDelivery>,
) -> Response {
    let context = admitted.context();
    let command_context = match command_context(context) {
        Ok(context) => context,
        Err(interruption) => {
            return render_infrastructure_failure(
                interruption_failure(interruption),
                Some(metadata.correlation_id()),
            );
        }
    };
    let key = request.idempotency_key.clone();
    match state
        .deliveries
        .submit_admitted(&command_context, &state.database, owner, record_id, request)
        .await
    {
        Ok(result) => accepted(result, &metadata),
        Err(BulkheadError::NotAdmitted(error)) => admission_failure(error, &metadata),
        Err(BulkheadError::Operation(OperationError::Failed(error))) => {
            submit_failure(error, &key, &metadata)
        }
        Err(BulkheadError::Operation(OperationError::Interrupted(reason))) => {
            submit_failure(SubmitError::Interrupted(reason), &key, &metadata)
        }
    }
}

fn command_context(context: &OperationContext) -> Result<OperationContext, Interruption> {
    context.check()?;
    let remaining = context.remaining();
    let fractional = remaining / 10;
    let reserve = fractional
        .min(RESPONSE_RESERVE_MAX)
        .max(Duration::from_nanos(1));
    let work = remaining.saturating_sub(reserve);
    if work.is_zero() {
        return Err(Interruption::DeadlineExceeded);
    }
    context
        .child(work)
        .map(|owner| owner.into_context())
        .map_err(|_| Interruption::DeadlineExceeded)
}

#[derive(Serialize)]
struct SubmitResponse<'a> {
    outcome: SubmitDisposition,
    delivery: Delivery,
    request_id: &'a str,
}

fn accepted(result: SubmitResult, metadata: &TrustedRequestMetadata) -> Response {
    (
        StatusCode::ACCEPTED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(SubmitResponse {
            outcome: result.disposition,
            delivery: result.delivery,
            request_id: metadata.correlation_id().as_str(),
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct UncertainResponse<'a> {
    outcome: &'static str,
    code: &'static str,
    idempotency_key: &'a str,
    reconciliation_path: String,
    message: &'static str,
    request_id: &'a str,
}

fn submit_failure(error: SubmitError, key: &str, metadata: &TrustedRequestMetadata) -> Response {
    match error {
        SubmitError::Invalid(_) => problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_delivery_command",
            "the delivery command is invalid",
            metadata,
        ),
        SubmitError::Rejected(SubmitRejection::RecordNotObserved) => problem(
            StatusCode::NOT_FOUND,
            "record_not_observed",
            "the target record was not observed",
            metadata,
        ),
        SubmitError::Rejected(SubmitRejection::StaleGeneration { .. }) => problem(
            StatusCode::CONFLICT,
            "stale_record_generation",
            "the target record generation changed",
            metadata,
        ),
        SubmitError::Rejected(SubmitRejection::IdempotencyConflict) => problem(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "the idempotency key is retained with different command input",
            metadata,
        ),
        SubmitError::Uncertain(uncertain) => uncertain_response(&uncertain, key, metadata),
        SubmitError::Interrupted(interruption) => render_infrastructure_failure(
            interruption_failure(interruption),
            Some(metadata.correlation_id()),
        ),
        SubmitError::Storage(error) if error.is_pool_unavailable() => {
            render_infrastructure_failure(HttpFailure::Unavailable, Some(metadata.correlation_id()))
        }
        SubmitError::Storage(_) => {
            render_infrastructure_failure(HttpFailure::Internal, Some(metadata.correlation_id()))
        }
    }
}

fn uncertain_response(
    uncertain: &UncertainSubmission,
    key: &str,
    metadata: &TrustedRequestMetadata,
) -> Response {
    let code = match uncertain {
        UncertainSubmission::Interrupted(_) => "submission_interrupted",
        UncertainSubmission::Atomic(error) => match &**error {
            batter::sqlx::PgAtomicUncertainty::CommitUnconfirmed { .. } => {
                "commit_acknowledgement_lost"
            }
            batter::sqlx::PgAtomicUncertainty::RollbackUnconfirmed { .. } => {
                "rollback_acknowledgement_lost"
            }
            batter::sqlx::PgAtomicUncertainty::ScopeLost { .. } => "submission_scope_uncertain",
        },
    };
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CACHE_CONTROL, "no-store")],
        Json(UncertainResponse {
            outcome: "uncertain",
            code,
            idempotency_key: key,
            reconciliation_path: format!("/delivery-commands/{key}"),
            message: "query the retained key; absence while the transaction settles does not prove rollback",
            request_id: metadata.correlation_id().as_str(),
        }),
    )
        .into_response()
}

async fn get_delivery(
    State(state): State<AppState>,
    Extension(owner): Extension<OwnerId>,
    Extension(metadata): Extension<TrustedRequestMetadata>,
    admitted: AdmittedRequest,
    Path(delivery_id): Path<Uuid>,
) -> Response {
    let context = admitted.context();
    let result = state
        .database
        .run(
            context,
            Admission::Reject,
            "delivery.read",
            |scope| async move { state.deliveries.get_by_id(&scope, owner, delivery_id).await },
        )
        .await;
    admitted_query_response(result, QueryProjection::Status, &metadata)
}

async fn get_delivery_by_key(
    State(state): State<AppState>,
    Extension(owner): Extension<OwnerId>,
    Extension(metadata): Extension<TrustedRequestMetadata>,
    admitted: AdmittedRequest,
    Path(idempotency_key): Path<String>,
) -> Response {
    let context = admitted.context();
    let result = state
        .database
        .run(
            context,
            Admission::Reject,
            "delivery.reconcile",
            |scope| async move {
                state
                    .deliveries
                    .get_by_key(&scope, owner, &idempotency_key)
                    .await
            },
        )
        .await;
    admitted_query_response(result, QueryProjection::Reconciliation, &metadata)
}

fn admitted_query_response(
    result: Result<Option<Delivery>, BulkheadError<QueryError>>,
    projection: QueryProjection,
    metadata: &TrustedRequestMetadata,
) -> Response {
    match result {
        Ok(value) => query_response(Ok(value), projection, metadata),
        Err(BulkheadError::NotAdmitted(error)) => admission_failure(error, metadata),
        Err(BulkheadError::Operation(OperationError::Failed(error))) => {
            query_response(Err(error), projection, metadata)
        }
        Err(BulkheadError::Operation(OperationError::Interrupted(reason))) => {
            render_infrastructure_failure(
                interruption_failure(reason),
                Some(metadata.correlation_id()),
            )
        }
    }
}

#[derive(Serialize)]
struct DeliveryResponse<'a> {
    outcome: &'static str,
    delivery: Delivery,
    request_id: &'a str,
}

#[derive(Serialize)]
struct NotObservedResponse<'a> {
    outcome: &'static str,
    message: &'static str,
    request_id: &'a str,
}

fn query_response(
    result: Result<Option<Delivery>, QueryError>,
    reconciliation: QueryProjection,
    metadata: &TrustedRequestMetadata,
) -> Response {
    let reconciliation = reconciliation == QueryProjection::Reconciliation;
    match result {
        Ok(Some(delivery)) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(DeliveryResponse {
                outcome: "observed",
                delivery,
                request_id: metadata.correlation_id().as_str(),
            }),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            Json(NotObservedResponse {
                outcome: "not_observed",
                message: if reconciliation {
                    "absence while an original transaction settles does not prove rollback"
                } else {
                    "the delivery was not observed for this owner"
                },
                request_id: metadata.correlation_id().as_str(),
            }),
        )
            .into_response(),
        Err(QueryError::Invalid(_)) => problem(
            StatusCode::BAD_REQUEST,
            "invalid_delivery_query",
            "the delivery query is invalid",
            metadata,
        ),
        Err(QueryError::Interrupted(interruption)) => render_infrastructure_failure(
            interruption_failure(interruption),
            Some(metadata.correlation_id()),
        ),
        Err(QueryError::Storage(error)) if error.is_pool_unavailable() => {
            render_infrastructure_failure(HttpFailure::Unavailable, Some(metadata.correlation_id()))
        }
        Err(QueryError::Storage(_)) => {
            render_infrastructure_failure(HttpFailure::Internal, Some(metadata.correlation_id()))
        }
    }
}

fn admission_failure(error: AdmissionError, metadata: &TrustedRequestMetadata) -> Response {
    let failure = match error {
        AdmissionError::Overloaded => HttpFailure::Overloaded,
        AdmissionError::Closed => HttpFailure::Unavailable,
        AdmissionError::Interrupted(interruption) => interruption_failure(interruption),
    };
    render_infrastructure_failure(failure, Some(metadata.correlation_id()))
}

const fn interruption_failure(interruption: Interruption) -> HttpFailure {
    match interruption {
        Interruption::Cancelled => HttpFailure::Cancelled,
        Interruption::DeadlineExceeded => HttpFailure::DeadlineExceeded,
    }
}

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum QueryProjection {
    Reconciliation,
    Status,
}
