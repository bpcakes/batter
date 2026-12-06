use crate::{
    HttpObservationLevel, ReadinessDecision, ReadinessPolicy, browser::PrivateResponsePolicy,
    correlation, readiness::ReadinessRenderer, readiness::dependency_readiness,
    rendering::PolicyResponse,
};
use axum::{
    Router,
    extract::Request,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{MethodRouter, get},
};
use std::{error::Error, fmt, sync::Arc};

/// Shared probe router, reserved literal paths, and optional private-response
/// policy used by both [`super::HttpBoundary`] and [`super::ProbeBoundary`].
pub(super) struct Probes {
    router: Router,
    paths: Vec<ProbePath>,
    policy: Option<PrivateResponsePolicy>,
}

impl Probes {
    pub(super) fn new() -> Self {
        Self {
            router: Router::new(),
            paths: Vec::new(),
            policy: None,
        }
    }

    pub(super) fn liveness(path: ProbePath) -> Self {
        Self::with_first(path, liveness())
    }

    pub(super) fn rendered_liveness<F>(path: ProbePath, render: F) -> Self
    where
        F: Fn(&Parts) -> Response + Send + Sync + 'static,
    {
        Self::with_first(path, wrap_rendered_liveness(render))
    }

    pub(super) fn readiness<E: Send + Sync + 'static>(
        path: ProbePath,
        policy: ReadinessPolicy<E>,
    ) -> Self {
        Self::with_first(path, get(dependency_readiness::<E>).with_state(policy))
    }

    pub(super) fn rendered_readiness<E, F>(
        path: ProbePath,
        policy: ReadinessPolicy<E>,
        render: F,
    ) -> Self
    where
        E: Send + Sync + 'static,
        F: Fn(ReadinessDecision, &Parts) -> Response + Send + Sync + 'static,
    {
        Self::with_first(path, wrap_rendered_readiness(policy, render))
    }

    fn with_first(path: ProbePath, method_router: MethodRouter) -> Self {
        Self {
            router: Router::new().route(path.as_str(), method_router),
            paths: vec![path],
            policy: None,
        }
    }

    pub(super) fn set_policy(&mut self, policy: PrivateResponsePolicy) {
        self.policy = Some(policy);
    }

    pub(super) fn add_liveness(self, path: ProbePath) -> Result<Self, ProbeRegistrationError> {
        self.add_route(path, liveness())
    }

    pub(super) fn add_rendered_liveness<F>(
        self,
        path: ProbePath,
        render: F,
    ) -> Result<Self, ProbeRegistrationError>
    where
        F: Fn(&Parts) -> Response + Send + Sync + 'static,
    {
        self.add_route(path, wrap_rendered_liveness(render))
    }

    pub(super) fn add_readiness<E: Send + Sync + 'static>(
        self,
        path: ProbePath,
        policy: ReadinessPolicy<E>,
    ) -> Result<Self, ProbeRegistrationError> {
        self.add_route(path, get(dependency_readiness::<E>).with_state(policy))
    }

    pub(super) fn add_rendered_readiness<E, F>(
        self,
        path: ProbePath,
        policy: ReadinessPolicy<E>,
        render: F,
    ) -> Result<Self, ProbeRegistrationError>
    where
        E: Send + Sync + 'static,
        F: Fn(ReadinessDecision, &Parts) -> Response + Send + Sync + 'static,
    {
        self.add_route(path, wrap_rendered_readiness(policy, render))
    }

    pub(super) fn into_parts(self) -> (Router, Vec<ProbePath>, Option<PrivateResponsePolicy>) {
        (self.router, self.paths, self.policy)
    }

    pub(super) fn into_layered_router(self) -> Router {
        match self.policy {
            Some(policy) => self.router.layer(policy),
            None => self.router,
        }
    }

    /// Reserve `path` and move the router directly into the new route, so no
    /// placeholder router is built in its place.
    fn add_route(
        mut self,
        path: ProbePath,
        method_router: MethodRouter,
    ) -> Result<Self, ProbeRegistrationError> {
        if self.paths.contains(&path) {
            return Err(ProbeRegistrationError::DuplicatePath);
        }
        self.paths.push(path);
        self.router = self.router.route(path.as_str(), method_router);
        Ok(self)
    }
}

fn wrap_rendered_liveness<F>(render: F) -> MethodRouter
where
    F: Fn(&Parts) -> Response + Send + Sync + 'static,
{
    rendered_liveness(Arc::new(move |parts| PolicyResponse::new(render(parts))))
}

fn wrap_rendered_readiness<E, F>(policy: ReadinessPolicy<E>, render: F) -> MethodRouter
where
    E: Send + Sync + 'static,
    F: Fn(ReadinessDecision, &Parts) -> Response + Send + Sync + 'static,
{
    rendered_readiness(
        policy,
        Arc::new(move |decision, parts| PolicyResponse::new(render(decision, parts))),
    )
}

/// Serve the empty-body liveness probe: answering at all is the signal.
fn liveness() -> MethodRouter {
    get(|| async { StatusCode::OK })
}

/// An application renderer for liveness probe responses.
type LivenessRenderer = dyn Fn(&Parts) -> PolicyResponse + Send + Sync;

/// Serve liveness with the application's response and the empty-body probe's
/// fixed 200 status and default completion severity.
fn rendered_liveness(render: Arc<LivenessRenderer>) -> MethodRouter {
    get(move |request: Request| {
        let render = render.clone();
        async move {
            let mut response = render(&renderer_parts(request)).into_response();
            // Answering at all is the liveness signal; no renderer can change
            // its status or, through an override, its completion severity.
            *response.status_mut() = StatusCode::OK;
            response.extensions_mut().remove::<HttpObservationLevel>();
            response
        }
    })
}

/// Serve one fresh readiness decision per request with the application's
/// response; the policy then applies the decision's status and extensions.
fn rendered_readiness<E>(policy: ReadinessPolicy<E>, render: Arc<ReadinessRenderer>) -> MethodRouter
where
    E: Send + Sync + 'static,
{
    get(move |request: Request| {
        let (policy, render) = (policy.clone(), render.clone());
        async move { policy.render(&renderer_parts(request), render.as_ref()) }
    })
}

/// The probe request's metadata without its body or private operational state.
fn renderer_parts(request: Request) -> Parts {
    let (parts, body) = request.into_parts();
    drop(body);
    correlation::renderer_parts(parts)
}

/// A validated, literal route for a process probe.
///
/// Probe paths deliberately accept only absolute ASCII paths made from
/// unreserved URI characters. Axum capture, wildcard and legacy pattern syntax
/// cannot be represented, so a probe cannot become a public fallback for
/// guarded application routes.
///
/// ```
/// use batter_axum::ProbePath;
///
/// let path = ProbePath::new("/health/live")?;
/// assert_eq!(path.as_str(), "/health/live");
/// # Ok::<(), batter_axum::ProbePathError>(())
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[must_use = "retain the validated probe path"]
pub struct ProbePath(&'static str);

impl ProbePath {
    /// Validate one absolute, literal probe path.
    ///
    /// Each non-empty segment may contain only ASCII letters, digits, `-`,
    /// `.`, `_`, or `~`. Empty, dot, capture, wildcard, query, fragment and
    /// percent-encoded segments are rejected. `/` is accepted as the root
    /// literal. The input is retained only after validation and is never
    /// included in the sanitized error.
    pub fn new(path: &'static str) -> Result<Self, ProbePathError> {
        validate_probe_path(path)?;
        Ok(Self(path))
    }

    /// Return the exact validated route handed to Axum.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

fn validate_probe_path(path: &str) -> Result<(), ProbePathError> {
    if !path.starts_with('/') {
        return Err(ProbePathError::NotAbsolute);
    }
    if path == "/" {
        return Ok(());
    }
    if path.len() > 256 {
        return Err(ProbePathError::TooLong);
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() {
            return Err(ProbePathError::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return Err(ProbePathError::DotSegment);
        }
        if segment
            .bytes()
            .any(|byte| !byte.is_ascii_alphanumeric() && !b"-._~".contains(&byte))
        {
            return Err(ProbePathError::NonLiteralSegment);
        }
    }
    Ok(())
}

/// Sanitized failure to construct a literal [`ProbePath`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProbePathError {
    /// The path is empty or does not begin with `/`.
    NotAbsolute,
    /// The path is longer than the boundary's fixed configuration limit.
    TooLong,
    /// The path contains a repeated separator or trailing slash.
    EmptySegment,
    /// The path contains `.` or `..` as a complete segment.
    DotSegment,
    /// A segment contains route syntax or a non-unreserved character.
    NonLiteralSegment,
}

impl fmt::Display for ProbePathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotAbsolute => "probe path must be absolute",
            Self::TooLong => "probe path is too long",
            Self::EmptySegment => "probe path contains an empty segment",
            Self::DotSegment => "probe path contains a dot segment",
            Self::NonLiteralSegment => "probe path contains non-literal route syntax",
        })
    }
}

impl Error for ProbePathError {}

/// Sanitized failure to register a probe in an [`HttpBoundary`](crate::HttpBoundary).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProbeRegistrationError {
    /// The same literal path was already assigned to another probe.
    DuplicatePath,
}

impl fmt::Display for ProbeRegistrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::DuplicatePath => "probe path is already registered",
        })
    }
}

impl Error for ProbeRegistrationError {}
