use axum::{
    extract::Request,
    http::{self, HeaderMap, HeaderName, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tower::{Layer, Service};

const REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");
const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const NO_REFERRER: &str = "no-referrer";
const SAME_ORIGIN: &str = "same-origin";

/// Tower layer setting `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, and a strict
/// `Referrer-Policy` (`same-origin` or `no-referrer`) on every inner response. Preserves inner
/// `no-referrer`; apply after route assembly (outside mutation checks, inside observation).
///
/// ```
/// use axum::{Router, middleware, routing::get};
/// use batter_axum::{browser::PrivateResponsePolicy, low_level::operational_http};
///
/// // These pages submit same-origin HTML forms to an exact-origin mutation check.
/// let forms = Router::new()
///     .route("/account", get(|| async { "form page" }).post(|| async { "saved" }))
///     .layer(PrivateResponsePolicy::SameOriginReferrer);
/// // These URLs must not reach even same-origin logs; pages mutate through `fetch`.
/// let reports = Router::new()
///     .route("/reports", get(|| async { "report" }))
///     .fallback(|| async { "private fallback" })
///     .layer(PrivateResponsePolicy::NoReferrer);
/// let app: Router = forms.merge(reports).layer(middleware::from_fn(operational_http));
/// # let _ = app;
/// ```
///
/// ```compile_fail,E0599
/// let weaker = batter_axum::browser::PrivateResponsePolicy::StrictOriginWhenCrossOrigin;
/// ```
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrivateResponsePolicy {
    /// `Referrer-Policy: same-origin` (default), withholding referrers cross-origin while keeping
    /// exact-origin HTML form submissions working.
    #[default]
    SameOriginReferrer,
    /// `Referrer-Policy: no-referrer`, which also withholds same-origin referrers
    /// and makes every HTML form post carry `Origin: null`.
    NoReferrer,
}

impl PrivateResponsePolicy {
    /// Overwrite `Cache-Control`, `X-Content-Type-Options`, and `Referrer-Policy` in `headers`.
    ///
    /// ```
    /// use axum::http::{HeaderMap, HeaderValue, header};
    /// use batter_axum::browser::PrivateResponsePolicy;
    ///
    /// let mut headers = HeaderMap::new();
    /// headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("public"));
    /// headers.insert("referrer-policy", HeaderValue::from_static("unsafe-url"));
    /// PrivateResponsePolicy::NoReferrer.apply(&mut headers);
    /// assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    /// assert_eq!(headers["referrer-policy"], "no-referrer");
    /// assert_eq!(headers["x-content-type-options"], "nosniff");
    ///
    /// // A later default application keeps the stricter existing value.
    /// PrivateResponsePolicy::SameOriginReferrer.apply(&mut headers);
    /// assert_eq!(headers["referrer-policy"], "no-referrer");
    /// ```
    pub fn apply(self, headers: &mut HeaderMap) {
        let referrer = match self {
            Self::NoReferrer => NO_REFERRER,
            Self::SameOriginReferrer if only_no_referrer(headers) => NO_REFERRER,
            Self::SameOriginReferrer => SAME_ORIGIN,
        };
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(REFERRER_POLICY, HeaderValue::from_static(referrer));
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    }
}

fn only_no_referrer(headers: &HeaderMap) -> bool {
    let mut fields = headers.get_all(REFERRER_POLICY).iter();
    fields.next().is_some_and(is_no_referrer) && fields.all(is_no_referrer)
}

fn is_no_referrer(field: &HeaderValue) -> bool {
    field.as_bytes() == NO_REFERRER.as_bytes()
}

impl<S> Layer<S> for PrivateResponsePolicy {
    type Service = PrivateResponseService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PrivateResponseService {
            inner,
            policy: *self,
        }
    }
}

/// Tower service produced by [`PrivateResponsePolicy`], applying [`PrivateResponsePolicy::apply`]
/// to every inner response and passing service errors through unchanged.
#[derive(Clone, Debug)]
pub struct PrivateResponseService<S> {
    inner: S,
    policy: PrivateResponsePolicy,
}

impl<S, R, B> Service<R> for PrivateResponseService<S>
where
    S: Service<R, Response = http::Response<B>>,
{
    type Response = http::Response<B>;
    type Error = S::Error;
    type Future = PrivateResponseFuture<S::Future>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: R) -> Self::Future {
        PrivateResponseFuture {
            inner: self.inner.call(request),
            policy: self.policy,
        }
    }
}

pin_project_lite::pin_project! {
    /// Response future of [`PrivateResponseService`].
    pub struct PrivateResponseFuture<F> {
        #[pin]
        inner: F,
        policy: PrivateResponsePolicy,
    }
}

impl<F, B, E> Future for PrivateResponseFuture<F>
where
    F: Future<Output = Result<http::Response<B>, E>>,
{
    type Output = Result<http::Response<B>, E>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let mut response = ready!(this.inner.poll(context))?;
        this.policy.apply(response.headers_mut());
        Poll::Ready(Ok(response))
    }
}

/// Compatibility helper applying [`PrivateResponsePolicy::SameOriginReferrer`] via
/// [`PrivateResponsePolicy::apply`] to `headers`.
///
/// ```
/// use axum::http::{HeaderMap, header};
/// use batter_axum::browser::apply_private_response_headers;
///
/// let mut headers = HeaderMap::new();
/// apply_private_response_headers(&mut headers);
/// assert_eq!(headers[header::CACHE_CONTROL], "no-store");
/// assert_eq!(headers["referrer-policy"], "same-origin");
/// assert_eq!(headers["x-content-type-options"], "nosniff");
/// ```
pub fn apply_private_response_headers(headers: &mut HeaderMap) {
    PrivateResponsePolicy::SameOriginReferrer.apply(headers);
}

/// Compatibility middleware applying `PrivateResponsePolicy::SameOriginReferrer` (ignores router
/// state; prefer layering [`PrivateResponsePolicy`] directly to choose the referrer policy).
///
/// ```
/// use axum::{Router, middleware, routing::get};
/// use batter_axum::{browser::private_response, low_level::operational_http};
///
/// // Existing composition that deliberately keeps the same-origin default.
/// let private = Router::new()
///     .route("/session", get(|| async { "private" }))
///     .fallback(|| async { "private fallback" })
///     .layer(middleware::from_fn(private_response));
/// let app: Router = private.layer(middleware::from_fn(operational_http));
/// # let _ = app;
/// ```
pub async fn private_response(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    PrivateResponsePolicy::SameOriginReferrer.apply(response.headers_mut());
    response
}
