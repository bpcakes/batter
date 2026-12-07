//! Protected authenticated HTTP admission with native atomic quotas.

use crate::quota::{Checks, ConsumptionError, Quota, RunResult, observation::CheckObservation};
use axum::{
    Json, Router,
    extract::{ConnectInfo, FromRequestParts, Request, State},
    handler::Handler,
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use batter_axum::{
    RequestInterruptionResponder, RequestPolicy,
    low_level::{RouterClient, operational_http_with_quota, request_admission},
    quota_observation::QuotaRecorder,
};
use batter_core::{
    operation::{OperationContext, OperationError},
    registration::RegistrationTarget,
};
use runlimit_core::{Check, Denial, KeyHasher, Limiter, PolicySubject, QuotaMode, RateLimitPolicy};
use std::{
    convert::Infallible,
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

#[cfg(doctest)]
mod derivation_contract;
mod test_client;

pub use test_client::TestClient;

/// Supplied only by this boundary's native or explicit test transport.
#[derive(Clone, Copy)]
pub struct DirectPeer(IpAddr);
impl DirectPeer {
    /// The transport peer's address, never inferred from forwarding headers.
    pub fn ip(self) -> IpAddr {
        self.0
    }
}

/// Authentication can await native work under the request budget, but cannot read a body.
pub struct AuthInput {
    /// Owned request headers. Credential interpretation belongs to the application.
    pub headers: HeaderMap,
    /// Peer supplied by the serving boundary.
    pub peer: DirectPeer,
    /// Shared request budget and downward cancellation context.
    pub context: OperationContext,
}

/// Authenticated principal extractor; privately constructed by this boundary after auth.
///
/// ```
/// use batter_runlimit::http::Authenticated;
/// async fn handler(principal: Authenticated<&'static str>) -> String {
///     (*principal.principal()).to_owned()
/// }
/// ```
///
/// ```compile_fail
/// use batter_runlimit::http::Authenticated;
/// let forged = Authenticated("unverified");
/// ```
#[derive(Clone)]
pub struct Authenticated<P>(P);

impl<P> Authenticated<P> {
    /// Borrow the authenticated application principal.
    pub fn principal(&self) -> &P {
        &self.0
    }
}

impl<P, S> FromRequestParts<S> for Authenticated<P>
where
    P: Clone + Send + Sync + 'static,
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

/// Rejected public probe path configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PublicProbePathError {
    /// Axum route paths must start with a slash.
    #[error("public probe path must start with '/'")]
    NotAbsolute,
    /// A public probe must name one literal path, not a route pattern.
    #[error("public probe path must be literal, without capture or wildcard syntax")]
    Pattern,
}

/// Builder for literal `GET` (and `HEAD`) probe paths bypassing request admission, auth, and
/// quota. Disallows fallbacks, captures, and catch-alls; other methods return 405.
///
/// ```
/// use batter_runlimit::http::PublicProbes;
/// let probes = PublicProbes::new().get("/live", || async { "live" }).unwrap();
/// # let _ = probes;
/// ```
///
/// ```compile_fail
/// use batter_runlimit::http::PublicProbes;
/// fn accept(_: PublicProbes) {}
/// accept(axum::Router::new());
/// ```
///
/// ```compile_fail
/// use batter_runlimit::http::PublicProbes;
/// let _ = PublicProbes::new().method_not_allowed_fallback(|| async { "public" });
/// ```
#[must_use]
#[derive(Default)]
pub struct PublicProbes {
    router: Router,
}

impl PublicProbes {
    /// Start an empty explicit probe set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a literal public `GET` (and `HEAD`) path without admission, auth, or quota.
    /// Returns [`PublicProbePathError`] if `path` is relative or uses captures or wildcards.
    pub fn get<H, T>(mut self, path: &str, handler: H) -> Result<Self, PublicProbePathError>
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        if !path.starts_with('/') {
            return Err(PublicProbePathError::NotAbsolute);
        }
        if path
            .bytes()
            .any(|byte| matches!(byte, b'{' | b'}' | b'*' | b':'))
        {
            return Err(PublicProbePathError::Pattern);
        }
        self.router = self.router.route(path, get(handler));
        Ok(self)
    }
}

/// Invalid static policy configuration for a protected HTTP quota boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HttpQuotaConfigError {
    /// A protected HTTP boundary needs at least one native policy.
    #[error("at least one quota policy is required")]
    EmptyPolicies,
    /// Native atomic batches cannot combine enforced and shadow policies.
    #[error(
        "quota policy at index {index} uses {actual:?}, unlike the first policy's {first:?} mode"
    )]
    MixedQuotaModes {
        /// Quota mode of the first policy.
        first: QuotaMode,
        /// Index of the first policy with a different quota mode.
        index: usize,
        /// Quota mode at `index`.
        actual: QuotaMode,
    },
}

/// Per-policy key deriver handed to the subject selector; [`SubjectDeriver::derive`] binds
/// normalized material using the boundary's [`KeyHasher`] and policy.
pub struct SubjectDeriver<'a, Policy> {
    hasher: &'a KeyHasher,
    policy: &'a Policy,
}

impl<'a, Policy: RateLimitPolicy> SubjectDeriver<'a, Policy> {
    /// The policy this subject is derived for.
    pub const fn policy(&self) -> &'a Policy {
        self.policy
    }

    /// Derives the subject key from normalized `material`, which is read
    /// here and not retained, so it may borrow from the principal.
    pub fn derive(self, material: impl AsRef<[u8]>) -> DerivedSubject<'a, Policy> {
        DerivedSubject(self.hasher.hash_for(self.policy, material))
    }
}

/// A subject key the boundary derived for exactly one of its policies; only
/// [`SubjectDeriver::derive`] creates one.
pub struct DerivedSubject<'a, Policy: RateLimitPolicy>(PolicySubject<'a, Policy>);

/// HTTP boundary enforcing authentication, derived-subject selection, and atomic batch quota.
/// Not a pre-auth throttle; callbacks must not spawn unowned work.
pub struct HttpQuota<L, A, K>
where
    L: Limiter,
{
    quota: Quota<L>,
    policies: Vec<L::Policy>,
    hasher: KeyHasher,
    authenticate: A,
    subject: K,
    public_probes: Option<PublicProbes>,
}

impl<L, A, K> HttpQuota<L, A, K>
where
    L: Limiter + 'static,
    L::CheckAllError: ConsumptionError,
{
    /// Build a boundary with nonempty policies of one quota mode; native errors are stored as
    /// `Arc<E>`. The `subject` selector receives a [`SubjectDeriver`] and must return
    /// `deriver.derive(material)` as a [`DerivedSubject`].
    ///
    /// ```compile_fail
    /// use batter_runlimit::{ConsumptionError, Quota};
    /// use batter_runlimit::http::{AuthInput, DirectPeer, HttpQuota};
    /// use runlimit_core::{KeyHasher, Limiter};
    ///
    /// fn wrong_auth<L: Limiter + 'static>(quota: Quota<L>, policies: Vec<L::Policy>)
    /// where
    ///     L::CheckAllError: ConsumptionError,
    /// {
    ///     let hasher = KeyHasher::new([7; 32]).unwrap(); // Deterministic test secret only.
    ///     let _ = HttpQuota::new(
    ///         quota, policies, hasher,
    ///         |_wrong: u8| async { Ok::<&'static str, std::io::Error>("owner") },
    ///         |principal: &&'static str, _peer: DirectPeer, subject| subject.derive(*principal),
    ///     );
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use batter_runlimit::{ConsumptionError, Quota};
    /// use batter_runlimit::http::{AuthInput, DirectPeer, HttpQuota};
    /// use runlimit_core::{KeyHasher, Limiter};
    ///
    /// fn wrong_selector<L: Limiter + 'static>(quota: Quota<L>, policies: Vec<L::Policy>)
    /// where
    ///     L::CheckAllError: ConsumptionError,
    /// {
    ///     let hasher = KeyHasher::new([7; 32]).unwrap(); // Deterministic test secret only.
    ///     let _ = HttpQuota::new(
    ///         quota, policies, hasher,
    ///         |_input: AuthInput| async { Ok::<&'static str, std::io::Error>("owner") },
    ///         |_wrong: &u64, _peer: DirectPeer, subject| subject.derive("owner"),
    ///     );
    /// }
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use batter_runlimit::{ConsumptionError, Quota};
    /// use batter_runlimit::http::{AuthInput, DirectPeer, HttpQuota};
    /// use runlimit_core::{KeyHasher, Limiter, SubjectKey};
    ///
    /// fn returns_a_key<L: Limiter + 'static>(quota: Quota<L>, policies: Vec<L::Policy>)
    /// where
    ///     L::CheckAllError: ConsumptionError,
    /// {
    ///     let hasher = KeyHasher::new([7; 32]).unwrap(); // Deterministic test secret only.
    ///     let _ = HttpQuota::new(
    ///         quota, policies, hasher,
    ///         |_input: AuthInput| async { Ok::<&'static str, std::io::Error>("owner") },
    ///         |_principal: &&'static str, _peer: DirectPeer, _subject| {
    ///             SubjectKey::from_digest([1; 32])
    ///         },
    ///     );
    /// }
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use batter_runlimit::{ConsumptionError, Quota};
    /// use batter_runlimit::http::{AuthInput, DirectPeer, HttpQuota};
    /// use runlimit_core::{KeyHasher, Limiter};
    ///
    /// fn returns_a_foreign_subject<L: Limiter + 'static>(
    ///     quota: Quota<L>,
    ///     policies: Vec<L::Policy>,
    ///     other_policy: &'static L::Policy,
    /// ) where
    ///     L::CheckAllError: ConsumptionError,
    /// {
    ///     let hasher = KeyHasher::new([7; 32]).unwrap(); // Deterministic test secret only.
    ///     let other_hasher = KeyHasher::new([8; 32]).unwrap(); // Deterministic test secret only.
    ///     let _ = HttpQuota::new(
    ///         quota, policies, hasher,
    ///         |_input: AuthInput| async { Ok::<&'static str, std::io::Error>("owner") },
    ///         move |principal: &&'static str, _peer: DirectPeer, _subject| {
    ///             other_hasher.hash_for(other_policy, *principal)
    ///         },
    ///     );
    /// }
    /// ```
    ///
    /// ```compile_fail,E0423
    /// use batter_runlimit::{ConsumptionError, Quota};
    /// use batter_runlimit::http::{AuthInput, DerivedSubject, DirectPeer, HttpQuota};
    /// use runlimit_core::{KeyHasher, Limiter};
    ///
    /// fn wraps_a_foreign_subject<L: Limiter + 'static>(
    ///     quota: Quota<L>,
    ///     policies: Vec<L::Policy>,
    ///     other_policy: &'static L::Policy,
    /// ) where
    ///     L::CheckAllError: ConsumptionError,
    /// {
    ///     let hasher = KeyHasher::new([7; 32]).unwrap(); // Deterministic test secret only.
    ///     let other_hasher = KeyHasher::new([8; 32]).unwrap(); // Deterministic test secret only.
    ///     let _ = HttpQuota::new(
    ///         quota, policies, hasher,
    ///         |_input: AuthInput| async { Ok::<&'static str, std::io::Error>("owner") },
    ///         move |principal: &&'static str, _peer: DirectPeer, _subject| {
    ///             DerivedSubject(other_hasher.hash_for(other_policy, *principal))
    ///         },
    ///     );
    /// }
    /// ```
    pub fn new<P, AE, AF>(
        quota: Quota<L>,
        policies: Vec<L::Policy>,
        hasher: KeyHasher,
        authenticate: A,
        subject: K,
    ) -> Result<Self, HttpQuotaConfigError>
    where
        P: Clone + Send + Sync + 'static,
        AE: std::error::Error + Send + Sync + 'static,
        A: Fn(AuthInput) -> AF + Send + Sync + 'static,
        AF: Future<Output = Result<P, AE>> + Send + 'static,
        K: for<'a> Fn(
                &P,
                DirectPeer,
                SubjectDeriver<'a, L::Policy>,
            ) -> DerivedSubject<'a, L::Policy>
            + Send
            + Sync
            + 'static,
    {
        let Some(first) = policies.first() else {
            return Err(HttpQuotaConfigError::EmptyPolicies);
        };
        let first_mode = first.quota_mode();
        for (index, policy) in policies.iter().enumerate().skip(1) {
            let actual = policy.quota_mode();
            if actual != first_mode {
                return Err(HttpQuotaConfigError::MixedQuotaModes {
                    first: first_mode,
                    index,
                    actual,
                });
            }
        }
        Ok(Self {
            quota,
            policies,
            hasher,
            authenticate,
            subject,
            public_probes: None,
        })
    }

    /// Add literal public `GET` (and `HEAD`) probes that bypass admission, auth, and quota while
    /// sharing root HTTP observation. [`Self::prepare`] panics if a probe overlaps a protected
    /// `GET` route.
    pub fn with_public_probes(mut self, probes: PublicProbes) -> Self {
        self.public_probes = Some(probes);
        self
    }

    /// Assemble protected `routes` behind admission, authentication, quota, and root HTTP
    /// observation; handlers extract [`Authenticated<P>`]. Panics if a route overlaps
    /// [`with_public_probes`](Self::with_public_probes); response streaming outlives observation.
    pub fn prepare<P, AE, AF>(mut self, policy: RequestPolicy, routes: Router) -> PreparedHttp
    where
        P: Clone + Send + Sync + 'static,
        AE: std::error::Error + Send + Sync + 'static,
        A: Fn(AuthInput) -> AF + Send + Sync + 'static,
        AF: Future<Output = Result<P, AE>> + Send + 'static,
        K: for<'a> Fn(
                &P,
                DirectPeer,
                SubjectDeriver<'a, L::Policy>,
            ) -> DerivedSubject<'a, L::Policy>
            + Send
            + Sync
            + 'static,
    {
        let probes = self
            .public_probes
            .take()
            .map(|probes| {
                probes
                    .router
                    .layer(middleware::from_fn(discard_probe_writer))
            })
            .unwrap_or_default();
        // Axum route_layer excludes nested fallbacks; protect the whole Router.
        let business = routes
            .layer(middleware::from_fn_with_state(
                Arc::new(self),
                boundary::<L, A, K, P, AE, AF>,
            ))
            .layer(middleware::from_fn_with_state(policy, request_admission));
        PreparedHttp {
            router: business
                .merge(probes)
                .layer(middleware::from_fn(operational_http_with_quota)),
        }
    }
}

/// Cannot expose a Router that callers serve without required metadata.
///
/// ```compile_fail
/// fn bypass(prepared: batter_runlimit::http::PreparedHttp) -> axum::Router {
///     prepared
/// }
/// ```
pub struct PreparedHttp {
    router: Router,
}
impl PreparedHttp {
    /// Register connect-info HTTP serving on `target` as critical component `quota.http` (must be
    /// unique; listener must already be bound).
    pub fn register_in<T: RegistrationTarget + ?Sized>(
        self,
        target: &mut T,
        listener: tokio::net::TcpListener,
    ) -> Result<(), batter_core::RegistrationError> {
        batter_axum::low_level::register_http_with_connect_info_in(
            target,
            "quota.http",
            listener,
            self.router,
        )
    }
    /// Consume the prepared service into an in-process `TestClient` prepared identically to
    /// [`Self::register_in`].
    pub fn in_process(self) -> TestClient {
        TestClient {
            client: RouterClient::new(self.router),
        }
    }
}

async fn discard_probe_writer(mut request: Request, next: Next) -> Response {
    // The root observer still reports NotChecked, but application probe code
    // cannot claim the writer and fabricate a native quota outcome.
    let _ = QuotaRecorder::take(&mut request);
    next.run(request).await
}

#[derive(Clone, Copy)]
enum BoundaryRejection {
    MissingContext,
    MissingPeer,
    MissingObserver,
    AuthenticationRequired,
    QuotaExhausted,
    QuotaStorageCapacity,
    QuotaBackendFailed,
}

impl BoundaryRejection {
    fn status(self) -> StatusCode {
        match self {
            Self::MissingContext | Self::MissingPeer | Self::MissingObserver => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::AuthenticationRequired => StatusCode::UNAUTHORIZED,
            Self::QuotaExhausted => StatusCode::TOO_MANY_REQUESTS,
            Self::QuotaStorageCapacity | Self::QuotaBackendFailed => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::MissingContext => "missing_context",
            Self::MissingPeer => "missing_peer",
            Self::MissingObserver => "missing_observer",
            Self::AuthenticationRequired => "authentication_required",
            Self::QuotaExhausted => "quota_exhausted",
            Self::QuotaStorageCapacity => "quota_storage_capacity",
            Self::QuotaBackendFailed => "quota_backend_failed",
        }
    }
}

async fn boundary<L, A, K, P, AE, AF>(
    State(boundary): State<Arc<HttpQuota<L, A, K>>>,
    mut request: Request,
    next: Next,
) -> Response
where
    L: Limiter + 'static,
    L::CheckAllError: ConsumptionError,
    P: Clone + Send + Sync + 'static,
    AE: std::error::Error + Send + Sync + 'static,
    A: Fn(AuthInput) -> AF + Send + Sync + 'static,
    AF: Future<Output = Result<P, AE>> + Send,
    K: for<'a> Fn(&P, DirectPeer, SubjectDeriver<'a, L::Policy>) -> DerivedSubject<'a, L::Policy>
        + Send
        + Sync
        + 'static,
{
    // Never accept an already-installed principal as authentication evidence.
    request.extensions_mut().remove::<Authenticated<P>>();
    let Some(context) = request.extensions().get::<OperationContext>().cloned() else {
        return rejection(BoundaryRejection::MissingContext);
    };
    let interruption_responder = request
        .extensions()
        .get::<RequestInterruptionResponder>()
        .cloned()
        .expect("request admission installs an interruption responder");
    let Some(peer) = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| DirectPeer(peer.0.ip()))
    else {
        return rejection(BoundaryRejection::MissingPeer);
    };
    let Some(record) = QuotaRecorder::take(&mut request) else {
        return rejection(BoundaryRejection::MissingObserver);
    };
    let principal = match (boundary.authenticate)(AuthInput {
        headers: request.headers().clone(),
        peer,
        context: context.clone(),
    })
    .await
    {
        Ok(principal) => principal,
        Err(error) => {
            let mut response = rejection(BoundaryRejection::AuthenticationRequired);
            response.extensions_mut().insert(Arc::new(error));
            return response;
        }
    };
    let checks = boundary
        .policies
        .iter()
        .map(|policy| {
            let deriver = SubjectDeriver {
                hasher: &boundary.hasher,
                policy,
            };
            Check::new((boundary.subject)(&principal, peer, deriver).0)
        })
        .collect::<Vec<_>>();
    request.extensions_mut().insert(Authenticated(principal));
    match boundary
        .quota
        .run_recorded(
            &context,
            Checks::new(&checks).expect("construction rejects an empty policy list"),
            CheckObservation::Http(record),
            |_| async move { Ok::<_, Infallible>(next.run(request).await) },
        )
        .await
    {
        RunResult::Admitted {
            work: Ok(response), ..
        } => response,
        RunResult::Admitted {
            work: Err(OperationError::Failed(never)),
            ..
        } => match never {},
        RunResult::Admitted {
            work: Err(OperationError::Interrupted(reason)),
            ..
        }
        | RunResult::Interrupted { reason, .. } => interruption_responder.render(reason),
        RunResult::Backend { error, .. } => {
            let mut response = rejection(BoundaryRejection::QuotaBackendFailed);
            response.extensions_mut().insert(Arc::new(error));
            response
        }
        RunResult::Rejected { denial, .. } => {
            let (kind, retry_after) = match denial {
                Denial::QuotaExceeded(details) => (
                    BoundaryRejection::QuotaExhausted,
                    Some(details.retry_after()),
                ),
                Denial::StorageCapacity { retry_after } => {
                    (BoundaryRejection::QuotaStorageCapacity, retry_after)
                }
            };
            let mut response = rejection(kind);
            if let Some(seconds) = retry_after.map(|delay| delay.seconds()) {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
            }
            response
        }
    }
}

fn rejection(kind: BoundaryRejection) -> Response {
    (
        kind.status(),
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "code": kind.code() })),
    )
        .into_response()
}

#[cfg(test)]
mod boundary_rejection_tests {
    use super::*;

    #[test]
    fn fixed_status_and_code_values_are_pinned() {
        for (kind, status, code) in [
            (
                BoundaryRejection::MissingContext,
                StatusCode::INTERNAL_SERVER_ERROR,
                "missing_context",
            ),
            (
                BoundaryRejection::MissingPeer,
                StatusCode::INTERNAL_SERVER_ERROR,
                "missing_peer",
            ),
            (
                BoundaryRejection::MissingObserver,
                StatusCode::INTERNAL_SERVER_ERROR,
                "missing_observer",
            ),
            (
                BoundaryRejection::AuthenticationRequired,
                StatusCode::UNAUTHORIZED,
                "authentication_required",
            ),
            (
                BoundaryRejection::QuotaExhausted,
                StatusCode::TOO_MANY_REQUESTS,
                "quota_exhausted",
            ),
            (
                BoundaryRejection::QuotaStorageCapacity,
                StatusCode::SERVICE_UNAVAILABLE,
                "quota_storage_capacity",
            ),
            (
                BoundaryRejection::QuotaBackendFailed,
                StatusCode::SERVICE_UNAVAILABLE,
                "quota_backend_failed",
            ),
        ] {
            assert_eq!(kind.status(), status);
            assert_eq!(kind.code(), code);
        }
    }
}
