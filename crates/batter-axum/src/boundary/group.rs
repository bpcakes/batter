use super::{GroupGate, GuardedRouter, gate};
use crate::{
    RequestPolicy,
    browser::{
        CredentialAccess, MutationPolicy, MutationRejection, PrivateResponsePolicy,
        record_credential_access,
    },
    correlation,
    low_level::request_admission,
    rendering::PolicyResponse,
};
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use std::{error::Error, fmt, sync::Arc};

pub(super) const DEFAULT_GROUP: &str = "default";
const NAME_MAX_LEN: usize = 96;

type RejectionRenderer = dyn Fn(MutationRejection, &Parts) -> PolicyResponse + Send + Sync;

/// Per-group browser policy applying a [`PrivateResponsePolicy`] to all group responses
/// and gating unsafe-method mutation checks and
/// [`BrowserCredentials`](crate::browser::BrowserCredentials) access. Checks validate browser
/// signals only—not authentication, authorization, CORS, or full CSRF protection.
///
/// ```
/// use axum::response::IntoResponse;
/// use batter_axum::{
///     BrowserPolicy, MutationCheckWaiver,
///     browser::{BrowserOrigin, MutationPolicy, PrivateResponsePolicy},
/// };
///
/// let origin = BrowserOrigin::https("https://app.example")?;
/// let account = BrowserPolicy::with_mutation_checks(
///     PrivateResponsePolicy::SameOriginReferrer,
///     MutationPolicy::exact_origin(origin),
///     |rejection, _parts| (rejection.status(), rejection.code()).into_response(),
/// );
/// let reports = BrowserPolicy::without_mutation_checks(
///     PrivateResponsePolicy::NoReferrer,
///     MutationCheckWaiver::NoAmbientCredentials,
/// );
/// # let _ = (account, reports);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// ```compile_fail,E0599
/// let empty = batter_axum::BrowserPolicy::default();
/// ```
///
/// ```compile_fail,E0061
/// use batter_axum::{BrowserPolicy, browser::PrivateResponsePolicy};
///
/// let unstated = BrowserPolicy::without_mutation_checks(PrivateResponsePolicy::NoReferrer);
/// ```
#[derive(Clone)]
#[must_use = "pass the browser policy to GroupPolicy::browser"]
pub struct BrowserPolicy {
    response: PrivateResponsePolicy,
    mutation: MutationGate,
}

#[derive(Clone)]
enum MutationGate {
    Checked(Arc<MutationGuard>),
    Waived(MutationCheckWaiver),
}

struct MutationGuard {
    policy: MutationPolicy,
    render: Box<RejectionRenderer>,
}

/// Declared reason a browser group skips mutation checks in
/// [`BrowserPolicy::without_mutation_checks`]; controls whether unsafe-method requests
/// in that group may read [`BrowserCredentials`](crate::browser::BrowserCredentials).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MutationCheckWaiver {
    /// Mutating routes in this group authenticate without ambient cookies (e.g. bearer tokens).
    /// Extracting [`BrowserCredentials`](crate::browser::BrowserCredentials) on unsafe methods
    /// rejects with `UncheckedMutation` (sanitized 500); safe methods still present cookies.
    NoAmbientCredentials,
    /// The application verifies mutating requests itself (e.g. synchronizer tokens). Unsafe
    /// methods still present [`BrowserCredentials`](crate::browser::BrowserCredentials) without
    /// Batter checks; prefer [`BrowserPolicy::with_mutation_checks`] when possible.
    ApplicationChecksMutations,
}

impl BrowserPolicy {
    /// Apply `response` headers without browser mutation checks for the declared `waiver`.
    /// `NoAmbientCredentials` blocks [`BrowserCredentials`](crate::browser::BrowserCredentials) on
    /// unsafe methods; `ApplicationChecksMutations` allows them under application verification.
    pub fn without_mutation_checks(
        response: PrivateResponsePolicy,
        waiver: MutationCheckWaiver,
    ) -> Self {
        Self {
            response,
            mutation: MutationGate::Waived(waiver),
        }
    }

    /// Apply `response` headers and check unsafe-method requests synchronously via `render`.
    /// `render` must not block; passing requests expose `BrowserCredentials`.
    pub fn with_mutation_checks<F>(
        response: PrivateResponsePolicy,
        mutation: MutationPolicy,
        render: F,
    ) -> Self
    where
        F: Fn(MutationRejection, &Parts) -> Response + Send + Sync + 'static,
    {
        Self {
            response,
            mutation: MutationGate::Checked(Arc::new(MutationGuard {
                policy: mutation,
                render: Box::new(move |rejection, parts| {
                    PolicyResponse::new(render(rejection, parts))
                }),
            })),
        }
    }
}

/// Request policy with an optional browser policy and gate for one guarded route group.
/// Converting a [`RequestPolicy`] leaves both unset.
#[derive(Clone)]
#[must_use = "pass the group policy to HttpBoundary::new or RouteGroup::new"]
pub struct GroupPolicy {
    request: RequestPolicy,
    browser: Option<BrowserPolicy>,
    gate: Option<GroupGate>,
}

impl GroupPolicy {
    /// Admit the group's requests with `request` and add no browser policy.
    pub fn new(request: RequestPolicy) -> Self {
        Self {
            request,
            browser: None,
            gate: None,
        }
    }

    /// Admit the group's requests with `request` and apply `browser` around them.
    pub fn browser(request: RequestPolicy, browser: BrowserPolicy) -> Self {
        Self {
            request,
            browser: Some(browser),
            gate: None,
        }
    }

    /// Installs one [`GroupGate`] after admission. The gate cannot be replaced once installed.
    pub fn gated(request: RequestPolicy, gate: GroupGate) -> Self {
        Self {
            request,
            browser: None,
            gate: Some(gate),
        }
    }

    /// Runs the gate after admission and before browser mutation checks. Private response
    /// headers also cover disabled responses.
    ///
    /// ```
    /// use batter_axum::{BrowserPolicy, GroupGate, GroupPolicy, RequestPolicy};
    /// fn group(request: RequestPolicy, browser: BrowserPolicy, gate: GroupGate) -> GroupPolicy {
    ///     GroupPolicy::browser_gated(request, browser, gate)
    /// }
    /// ```
    pub fn browser_gated(request: RequestPolicy, browser: BrowserPolicy, gate: GroupGate) -> Self {
        Self {
            request,
            browser: Some(browser),
            gate: Some(gate),
        }
    }

    pub(super) fn apply(self, mut router: Router) -> Router {
        let Self {
            request,
            browser,
            gate,
        } = self;
        if let Some(browser) = &browser {
            router = router.layer(middleware::from_fn_with_state(
                browser.mutation.clone(),
                browser_gate,
            ));
        }
        if let Some(gate) = gate {
            router = router.layer(middleware::from_fn_with_state(
                (gate, request.clone()),
                gate::run,
            ));
        }
        router = router.layer(middleware::from_fn_with_state(request, group_admission));
        match browser {
            Some(browser) => router.layer(browser.response),
            None => router,
        }
    }
}

impl From<RequestPolicy> for GroupPolicy {
    fn from(request: RequestPolicy) -> Self {
        Self::new(request)
    }
}

// Cloned extension maps must not grant access under a different group's policy.
async fn group_admission(
    policy: State<RequestPolicy>,
    mut request: Request,
    next: Next,
) -> Response {
    request.extensions_mut().remove::<gate::GateRecord>();
    request.extensions_mut().remove::<CredentialAccess>();
    request_admission(policy, request, next).await
}

async fn browser_gate(
    State(gate): State<MutationGate>,
    mut request: Request,
    next: Next,
) -> Response {
    let access = if is_safe(request.method()) {
        CredentialAccess::Accepted
    } else {
        match &gate {
            MutationGate::Checked(guard) => match guard.policy.check(request.headers()) {
                Ok(()) => CredentialAccess::Accepted,
                Err(rejection) => {
                    let (parts, body) = request.into_parts();
                    drop(body);
                    return (guard.render)(rejection, &correlation::renderer_parts(parts))
                        .into_response();
                }
            },
            MutationGate::Waived(MutationCheckWaiver::ApplicationChecksMutations) => {
                CredentialAccess::Accepted
            }
            MutationGate::Waived(MutationCheckWaiver::NoAmbientCredentials) => {
                CredentialAccess::Refused
            }
        }
    };
    record_credential_access(request.extensions_mut(), access);
    next.run(request).await
}

fn is_safe(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    )
}

/// Named guarded route group with its own [`GroupPolicy`], added via
/// [`HttpBoundary::with_group`](crate::HttpBoundary::with_group). Must declare at least one
/// route and no fallback; assembly rejects routes that overlap another group on any path.
///
/// ```
/// use axum::{
///     response::IntoResponse,
///     routing::{get, post},
/// };
/// use batter_core::lifecycle::ShutdownHandle;
/// use batter_axum::{
///     AdmittedRequest, BrowserPolicy, GroupPolicy, GuardedRouter, HttpBoundary, ProbePath,
///     RequestPolicy, ResponseConstructionBudget, RouteGroup,
///     browser::{BrowserOrigin, MutationPolicy, PrivateResponsePolicy},
/// };
/// use std::time::Duration;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let policy = |seconds| -> Result<RequestPolicy, batter_core::ConfigurationError> {
///     let budget = ResponseConstructionBudget::new(Duration::from_secs(seconds))?;
///     Ok(RequestPolicy::new(control.operation_admission(), budget))
/// };
/// let uploads = GuardedRouter::new().route("/uploads", post(|| async { "stored" }));
/// let account = GuardedRouter::new().route(
///     "/account",
///     get(|| async { "profile" }).post(|admitted: AdmittedRequest| async move {
///         // The account group's own 10-second admission budget.
///         admitted.context().check().expect("admitted context");
///         "saved"
///     }),
/// );
/// let browser = BrowserPolicy::with_mutation_checks(
///     PrivateResponsePolicy::SameOriginReferrer,
///     MutationPolicy::exact_origin(BrowserOrigin::https("https://app.example")?),
///     |rejection, _parts| (rejection.status(), rejection.code()).into_response(),
/// );
/// let assembled = HttpBoundary::new(policy(10)?)
///     .with_liveness(ProbePath::new("/live")?)?
///     .with_group(RouteGroup::new("uploads", policy(90)?, uploads))?
///     .with_group(RouteGroup::new(
///         "account",
///         GroupPolicy::browser(policy(10)?, browser),
///         account,
///     ))?
///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
///     .await?;
/// # let _ = assembled.in_process();
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0308
/// # use batter_axum::{RequestPolicy, RouteGroup};
/// # fn invalid(policy: RequestPolicy) {
/// let group = RouteGroup::new("uploads", policy, axum::Router::new());
/// # }
/// ```
#[must_use = "add the route group with HttpBoundary::with_group"]
pub struct RouteGroup {
    pub(super) name: &'static str,
    pub(super) policy: GroupPolicy,
    pub(super) routes: GuardedRouter,
}

impl RouteGroup {
    /// Create a named route group with `policy` around `routes`.
    /// `name` must be 1–96 ASCII alphanumeric, `.`, `_`, or `-` bytes.
    pub fn new(name: &'static str, policy: impl Into<GroupPolicy>, routes: GuardedRouter) -> Self {
        Self {
            name,
            policy: policy.into(),
            routes,
        }
    }

    pub(super) fn validate(&self) -> Result<(), RouteGroupError> {
        if self.name.is_empty()
            || self.name.len() > NAME_MAX_LEN
            || !self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(RouteGroupError::InvalidName);
        }
        if self.routes.route_patterns.is_empty() && self.routes.declared.is_empty() {
            return Err(RouteGroupError::NoRoutes);
        }
        if self.routes.declares_fallback {
            return Err(RouteGroupError::DeclaresFallback);
        }
        Ok(())
    }
}

/// Sanitized failure to add a [`RouteGroup`] to an [`HttpBoundary`](crate::HttpBoundary).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RouteGroupError {
    /// Names must be 1–96 ASCII alphanumeric, `.`, `_` or `-` bytes.
    InvalidName,
    /// Another group in this boundary already uses the name; the routes passed
    /// to `assemble` are the group named `default`.
    DuplicateName(&'static str),
    /// The group declares no guarded route.
    NoRoutes,
    /// The group declares a root or nested fallback; only the default group
    /// owns fallbacks.
    DeclaresFallback,
}

impl fmt::Display for RouteGroupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => formatter.write_str("route group name is invalid"),
            Self::DuplicateName(name) => {
                write!(formatter, "route group name is already used: {name}")
            }
            Self::NoRoutes => formatter.write_str("route group declares no route"),
            Self::DeclaresFallback => {
                formatter.write_str("only the default route group can declare a fallback")
            }
        }
    }
}

impl Error for RouteGroupError {}
