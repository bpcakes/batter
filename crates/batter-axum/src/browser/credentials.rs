use super::{
    CookieHeaderError, CookieHeaderPolicy, CookieName, CookieValue, cookie_transport::read_fields,
};
use crate::HttpFailure;
use axum::{
    extract::FromRequestParts,
    http::{Extensions, HeaderValue, header, request::Parts},
    response::{IntoResponse, Response},
};
use std::{error::Error, fmt};

#[derive(Clone, Copy, Debug)]
pub(crate) enum CredentialAccess {
    Accepted,
    Refused,
}

pub(crate) fn record(extensions: &mut Extensions, access: CredentialAccess) {
    extensions.insert(access);
}

/// Extractor for request `Cookie` headers gated by the route group's
/// [`BrowserPolicy`](crate::BrowserPolicy) on arrival method. Safe methods always present
/// cookies; unsafe methods require passing checks or `ApplicationChecksMutations`,
/// otherwise rejecting with `UncheckedMutation` or `NoBrowserPolicy`.
///
/// ```
/// use axum::{
///     body::Body,
///     extract::Request,
///     http::{Method, StatusCode, header},
///     response::IntoResponse,
///     routing::post,
/// };
/// use batter_axum::{
///     BrowserPolicy, GroupPolicy, GuardedRouter, HttpBoundary, RequestPolicy,
///     ResponseConstructionBudget, RouteGroup,
///     browser::{
///         BrowserCredentials, BrowserOrigin, CookieHeaderPolicy, CookieName, MutationPolicy,
///         PrivateResponsePolicy,
///     },
/// };
/// use batter_core::lifecycle::ShutdownHandle;
/// use std::time::Duration;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let budget = ResponseConstructionBudget::new(Duration::from_secs(5))?;
/// let request_policy = || RequestPolicy::new(control.operation_admission(), budget);
///
/// async fn save(credentials: BrowserCredentials) -> impl IntoResponse {
///     let name = CookieName::new("__Host-session").expect("valid name");
///     match credentials.cookie(&name, CookieHeaderPolicy::TargetOnly) {
///         // Hand the opaque value to the application's session lookup.
///         Ok(Some(_session)) => StatusCode::NO_CONTENT,
///         Ok(None) => StatusCode::UNAUTHORIZED,
///         Err(_) => StatusCode::BAD_REQUEST,
///     }
/// }
///
/// let browser = BrowserPolicy::with_mutation_checks(
///     PrivateResponsePolicy::SameOriginReferrer,
///     MutationPolicy::exact_origin(BrowserOrigin::https("https://app.example")?),
///     |rejection, _parts| (rejection.status(), rejection.code()).into_response(),
/// );
/// let client = HttpBoundary::new(request_policy())
///     .with_group(RouteGroup::new(
///         "account",
///         GroupPolicy::browser(request_policy(), browser),
///         GuardedRouter::new().route("/account", post(save)),
///     ))?
///     .assemble(GuardedRouter::new())
///     .await?
///     .in_process();
///
/// let saved = Request::builder()
///     .method(Method::POST)
///     .uri("/account")
///     .header(header::ORIGIN, "https://app.example")
///     .header(header::COOKIE, "__Host-session=opaque")
///     .body(Body::empty())?;
/// assert_eq!(client.request(saved).await.status(), StatusCode::NO_CONTENT);
///
/// let forged = Request::builder()
///     .method(Method::POST)
///     .uri("/account")
///     .header(header::ORIGIN, "https://attacker.example")
///     .header(header::COOKIE, "__Host-session=opaque")
///     .body(Body::empty())?;
/// assert_eq!(client.request(forged).await.status(), StatusCode::FORBIDDEN);
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0451
/// use batter_axum::browser::BrowserCredentials;
///
/// fn forge() -> BrowserCredentials {
///     BrowserCredentials { cookies: Box::new([]) }
/// }
/// ```
///
/// ```compile_fail,E0277
/// use axum::extract::Request;
/// use batter_axum::browser::BrowserCredentials;
///
/// fn transplant(credentials: BrowserCredentials, mut request: Request) {
///     request.extensions_mut().insert(credentials);
/// }
/// ```
pub struct BrowserCredentials {
    cookies: Box<[HeaderValue]>,
}

impl BrowserCredentials {
    /// Read one exact named cookie across all `Cookie` request headers.
    /// Rejects duplicate targets, non-UTF8 fields, and malformed target values (`TargetOnly` ignores
    /// unrelated malformed pairs); returns empty target values unchanged.
    pub fn cookie(
        &self,
        name: &CookieName,
        policy: CookieHeaderPolicy,
    ) -> Result<Option<CookieValue<'_>>, CookieHeaderError> {
        read_fields(self.cookies.iter(), name, policy)
    }
}

impl fmt::Debug for BrowserCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrowserCredentials")
            .field("cookie_fields", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for BrowserCredentials {
    type Rejection = BrowserCredentialsRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        match parts.extensions.get::<CredentialAccess>() {
            Some(CredentialAccess::Accepted) => Ok(Self {
                cookies: parts
                    .headers
                    .get_all(header::COOKIE)
                    .iter()
                    .cloned()
                    .collect(),
            }),
            Some(CredentialAccess::Refused) => Err(BrowserCredentialsRejection::UncheckedMutation),
            None => Err(BrowserCredentialsRejection::NoBrowserPolicy),
        }
    }
}

/// Sanitized refusal to present browser credentials when the route group policy rejects them.
/// Responds like [`HttpFailure::Internal`] (500, `Cache-Control: no-store`); extract
/// `Result<BrowserCredentials, BrowserCredentialsRejection>` to customize the error response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum BrowserCredentialsRejection {
    /// The request reached no route group with a [`BrowserPolicy`](crate::BrowserPolicy), such as
    /// an ungrouped router or a group built without one.
    NoBrowserPolicy,
    /// A method other than `GET`, `HEAD`, `OPTIONS`, or `TRACE` reached a group configured with
    /// `MutationCheckWaiver::NoAmbientCredentials`.
    UncheckedMutation,
}

impl fmt::Display for BrowserCredentialsRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoBrowserPolicy => "request reached no route group with a browser policy",
            Self::UncheckedMutation => {
                "route group accepts no ambient browser credentials on unchecked mutations"
            }
        })
    }
}

impl Error for BrowserCredentialsRejection {}

impl IntoResponse for BrowserCredentialsRejection {
    fn into_response(self) -> Response {
        HttpFailure::Internal.into_response()
    }
}
