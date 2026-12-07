use crate::{HttpObservationLevel, rendering::PolicyResponse};
use axum::{
    extract::State,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use batter_core::{
    health::HealthReader,
    lifecycle::LifecycleStatus,
    readiness::{ReadinessCondition, ReadinessEvaluator, ReadinessUnreadyReason},
};
use std::convert::Infallible;
use tracing::Level;

pub use batter_core::readiness::ReadinessDecision;

/// Map a readiness decision to its default HTTP status: 200 for
/// [`ReadinessDecision::Ready`], 503 otherwise.
///
/// ```
/// use axum::http::StatusCode;
/// use batter_core::readiness::{ReadinessDecision, ReadinessUnreadyReason};
/// use batter_axum::readiness_status;
///
/// assert_eq!(readiness_status(ReadinessDecision::Ready), StatusCode::OK);
/// assert_eq!(
///     readiness_status(ReadinessDecision::Unready(ReadinessUnreadyReason::Starting)),
///     StatusCode::SERVICE_UNAVAILABLE,
/// );
/// ```
pub const fn readiness_status(decision: ReadinessDecision) -> StatusCode {
    match decision {
        ReadinessDecision::Ready => StatusCode::OK,
        ReadinessDecision::Unready(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Map a readiness decision to its default observation severity (`INFO` for `Ready`,
/// `Starting`, and `Draining`; `WARN` otherwise).
///
/// ```
/// use batter_core::readiness::{ReadinessDecision, ReadinessUnreadyReason};
/// use batter_axum::default_readiness_level;
/// use tracing::Level;
///
/// fn starting_is_debug(decision: ReadinessDecision) -> Level {
///     match decision {
///         ReadinessDecision::Unready(ReadinessUnreadyReason::Starting) => Level::DEBUG,
///         other => default_readiness_level(other),
///     }
/// }
///
/// assert_eq!(
///     starting_is_debug(ReadinessDecision::Unready(ReadinessUnreadyReason::Starting)),
///     Level::DEBUG,
/// );
/// assert_eq!(
///     starting_is_debug(ReadinessDecision::Unready(ReadinessUnreadyReason::Stopped)),
///     Level::WARN,
/// );
/// ```
pub const fn default_readiness_level(decision: ReadinessDecision) -> Level {
    match decision {
        ReadinessDecision::Ready
        | ReadinessDecision::Unready(
            ReadinessUnreadyReason::Starting | ReadinessUnreadyReason::Draining,
        ) => Level::INFO,
        ReadinessDecision::Unready(
            ReadinessUnreadyReason::Stopped
            | ReadinessUnreadyReason::Dependency(_)
            | ReadinessUnreadyReason::Condition(_),
        ) => Level::WARN,
    }
}

/// Read-only dependency, lifecycle, and application-condition readiness with explicit
/// severity policy. Reads never invoke probes or retain shutdown control; lifecycle is
/// checked last so drain overrides cached success. Mount outside admission.
///
/// ```
/// use axum::{Router, routing::get};
/// use batter_core::{health::HealthReader, lifecycle::ShutdownHandle};
/// use batter_axum::{ReadinessPolicy, low_level::dependency_readiness};
/// fn probes(control: ShutdownHandle, health: HealthReader<std::io::Error>) -> Router {
///     Router::new().route("/ready", get(dependency_readiness::<std::io::Error>))
///         .with_state(ReadinessPolicy::new(control.status(), health))
/// }
/// ```
///
/// ```compile_fail,E0308
/// use batter_core::{health::HealthReader, lifecycle::ShutdownHandle};
/// use batter_axum::ReadinessPolicy;
///
/// fn cannot_retain_control(control: ShutdownHandle, health: HealthReader<std::io::Error>) {
///     let policy = ReadinessPolicy::new(control, health);
/// }
/// ```
///
/// ```compile_fail,E0432
/// use batter_axum::ReadinessReason;
/// ```
///
/// ```compile_fail,E0432
/// use batter_core::readiness::ReadinessReason;
/// ```
#[must_use = "retain the configured policy; a discarded result keeps the previous severity"]
pub struct ReadinessPolicy<E> {
    evaluator: ReadinessEvaluator<E>,
    level: fn(ReadinessDecision) -> Level,
}

impl<E> Clone for ReadinessPolicy<E> {
    fn clone(&self) -> Self {
        Self {
            evaluator: self.evaluator.clone(),
            level: self.level,
        }
    }
}

impl ReadinessPolicy<Infallible> {
    /// Create a readiness policy using lifecycle and application conditions without a dependency
    /// monitor. Conditions run before the final lifecycle read and can only narrow readiness.
    ///
    /// ```
    /// use batter_axum::ReadinessPolicy;
    /// use batter_core::{lifecycle::ShutdownHandle, readiness::ReadinessCondition};
    /// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    /// let policy = ReadinessPolicy::lifecycle_only(control.status())
    ///     .with_condition(ReadinessCondition::new("application-state")?, || true);
    /// approval.approve();
    /// assert!(policy.decision().is_ready());
    /// # Ok::<(), batter_core::readiness::ReadinessConditionError>(())
    /// ```
    pub fn lifecycle_only(lifecycle: LifecycleStatus) -> Self {
        Self {
            evaluator: ReadinessEvaluator::lifecycle_only(lifecycle),
            level: default_readiness_level,
        }
    }
}

impl<E> ReadinessPolicy<E> {
    /// Select INFO for expected Starting/Draining, WARN for dependency,
    /// application-condition and Stopped failures.
    pub fn new(lifecycle: LifecycleStatus, dependency: HealthReader<E>) -> Self {
        Self {
            evaluator: ReadinessEvaluator::new(lifecycle, dependency),
            level: default_readiness_level,
        }
    }

    /// Override completion observation severity without changing HTTP status or body.
    /// The callback receives only the sanitized decision and runs during rendering.
    pub fn with_level(mut self, level: fn(ReadinessDecision) -> Level) -> Self {
        self.level = level;
        self
    }

    /// Narrow readiness with an accumulated [`ReadinessCondition`] predicate, evaluated only
    /// when lifecycle and any dependency are ready; returning `false` yields 503 (`WARN`).
    ///
    /// ```compile_fail,E0308
    /// use batter_axum::ReadinessPolicy;
    ///
    /// fn unvalidated(policy: ReadinessPolicy<std::io::Error>) {
    ///     let _ = policy.with_condition("key-leases", || true);
    /// }
    /// ```
    pub fn with_condition<F>(mut self, condition: ReadinessCondition, satisfied: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.evaluator = self.evaluator.with_condition(condition, satisfied);
        self
    }

    /// Obtain a fresh read-only decision. No dependency cause enters the response.
    pub fn decision(&self) -> ReadinessDecision {
        self.evaluator.decision()
    }

    /// Empty-body 200/503 with typed decision and severity response extensions.
    pub fn response(&self) -> Response {
        let decision = self.decision();
        self.finish(decision, Response::default())
    }

    pub(crate) fn render(&self, parts: &Parts, renderer: &ReadinessRenderer) -> Response {
        let decision = self.decision();
        self.finish(decision, renderer(decision, parts).into_response())
    }

    fn finish(&self, decision: ReadinessDecision, mut response: Response) -> Response {
        *response.status_mut() = readiness_status(decision);
        let extensions = response.extensions_mut();
        extensions.insert(decision);
        extensions.insert(HttpObservationLevel((self.level)(decision)));
        response
    }
}

pub(crate) type ReadinessRenderer =
    dyn Fn(ReadinessDecision, &Parts) -> PolicyResponse + Send + Sync;

/// Axum handler serving [`ReadinessPolicy`]'s read-only decision outside guarded routes.
pub async fn dependency_readiness<E>(State(policy): State<ReadinessPolicy<E>>) -> Response {
    policy.response()
}
