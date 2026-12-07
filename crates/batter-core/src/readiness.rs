//! Process readiness evaluation over lifecycle, dependency health, and app conditions.
//! Performs no probe I/O; samples dependency, then conditions (narrowing only), then
//! lifecycle so drain overrides earlier results. Adapters own HTTP/telemetry policy.

use crate::{
    health::{DependencyReadiness, DependencyUnreadyReason, HealthReader},
    lifecycle::{LifecycleStatus, Readiness as LifecycleReadiness},
    validation,
};
use std::{convert::Infallible, sync::Arc};

/// Exhaustive point-in-time process-readiness decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadinessDecision {
    /// Lifecycle and any configured dependency establish readiness, and
    /// every application condition is satisfied.
    Ready,
    /// The process is not ready for the contained reason.
    Unready(ReadinessUnreadyReason),
}

impl ReadinessDecision {
    /// Whether this decision establishes readiness.
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// The reason for an unready decision, if any.
    pub const fn unready_reason(self) -> Option<ReadinessUnreadyReason> {
        match self {
            Self::Ready => None,
            Self::Unready(reason) => Some(reason),
        }
    }
}

/// Exhaustive, sanitized reason for an unready decision with no cause data.
/// Carries [`DependencyUnreadyReason`] or a validated [`ReadinessUnreadyReason::Condition`].
///
/// ```compile_fail,E0004
/// use batter_core::readiness::ReadinessUnreadyReason as Reason;
/// fn category(reason: Reason) -> &'static str {
///     match reason {
///         Reason::Starting => "starting",
///         Reason::Draining => "draining",
///         Reason::Stopped => "stopped",
///         Reason::Dependency(_) => "dependency",
///     }
/// }
/// ```
///
/// ```
/// use batter_core::readiness::{ReadinessCondition, ReadinessUnreadyReason as Reason};
/// fn category(reason: Reason) -> &'static str {
///     match reason {
///         Reason::Starting => "starting",
///         Reason::Draining => "draining",
///         Reason::Stopped => "stopped",
///         Reason::Dependency(_) => "dependency",
///         Reason::Condition(_) => "condition",
///     }
/// }
/// let condition = ReadinessCondition::new("capacity").unwrap();
/// assert_eq!(category(Reason::Condition(condition)), "condition");
/// ```
///
/// ```compile_fail,E0308
/// use batter_core::{
///     health::HealthStatus,
///     readiness::ReadinessUnreadyReason,
/// };
///
/// let reason = ReadinessUnreadyReason::Dependency(HealthStatus::Healthy);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadinessUnreadyReason {
    /// Application approval, driver start, or component acknowledgement is outstanding.
    Starting,
    /// Admission has closed and shutdown is underway.
    Draining,
    /// The process coordinator has stopped.
    Stopped,
    /// Lifecycle is Ready, but dependency health does not establish readiness.
    Dependency(DependencyUnreadyReason),
    /// Lifecycle and dependency health are Ready, but this application
    /// condition is not satisfied.
    Condition(ReadinessCondition),
}

/// Validated name (1–96 ASCII alphanumeric, `.`, `_`, or `-` bytes) of a readiness
/// condition, attached with [`ReadinessEvaluator::with_condition`].
///
/// ```
/// use batter_core::readiness::{ReadinessCondition, ReadinessConditionError};
///
/// let leases = ReadinessCondition::new("key-leases")?;
/// assert_eq!(leases.as_str(), "key-leases");
/// assert_eq!(
///     ReadinessCondition::new("key leases"),
///     Err(ReadinessConditionError::InvalidName),
/// );
/// # Ok::<(), ReadinessConditionError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadinessCondition(&'static str);

impl ReadinessCondition {
    /// Validate a condition name. A rejected name is not retained.
    pub fn new(name: &'static str) -> Result<Self, ReadinessConditionError> {
        validation::name(name).map_err(|_| ReadinessConditionError::InvalidName)?;
        Ok(Self(name))
    }

    /// Return the validated name.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Sanitized failure to name a [`ReadinessCondition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadinessConditionError {
    /// Names must be 1–96 ASCII alphanumeric, dot, underscore, or hyphen bytes.
    #[error("invalid readiness condition name")]
    InvalidName,
}

/// Read-only, point-in-time evaluator over dependency health, conditions, and lifecycle.
/// Performs no probe I/O or state mutation; lifecycle is sampled last.
///
/// ```
/// use batter_core::{
///     health::{HealthMonitor, HealthPolicy},
///     lifecycle::ShutdownHandle,
///     readiness::{ReadinessDecision, ReadinessEvaluator, ReadinessUnreadyReason},
/// };
/// use std::{convert::Infallible, time::Duration};
///
/// let second = Duration::from_secs(1);
/// let policy = HealthPolicy::new(second, second, second * 3, second).unwrap();
/// let monitor = HealthMonitor::new(policy, || async { Ok::<_, Infallible>(()) });
/// let control = ShutdownHandle::new_unapproved();
/// let evaluator = ReadinessEvaluator::new(control.status(), monitor.reader());
/// assert_eq!(
///     evaluator.decision(),
///     ReadinessDecision::Unready(ReadinessUnreadyReason::Starting),
/// );
/// ```
pub struct ReadinessEvaluator<E> {
    lifecycle: LifecycleStatus,
    dependency: Option<HealthReader<E>>,
    conditions: Arc<[Condition]>,
}

#[derive(Clone)]
struct Condition {
    name: ReadinessCondition,
    satisfied: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl<E> Clone for ReadinessEvaluator<E> {
    fn clone(&self) -> Self {
        Self {
            lifecycle: self.lifecycle.clone(),
            dependency: self.dependency.clone(),
            conditions: self.conditions.clone(),
        }
    }
}

impl ReadinessEvaluator<Infallible> {
    /// Evaluate readiness from lifecycle and app conditions without a dependency monitor.
    /// Makes no claim about remote connectivity; no probe task or writer is created.
    ///
    /// ```
    /// use batter_core::{lifecycle::ShutdownHandle, readiness::ReadinessEvaluator};
    /// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    /// let readiness = ReadinessEvaluator::lifecycle_only(control.status());
    /// assert!(!readiness.decision().is_ready());
    /// approval.approve();
    /// assert!(readiness.decision().is_ready());
    /// control.request();
    /// assert!(!readiness.decision().is_ready());
    /// ```
    pub fn lifecycle_only(lifecycle: LifecycleStatus) -> Self {
        Self {
            lifecycle,
            dependency: None,
            conditions: Arc::new([]),
        }
    }
}

impl<E> ReadinessEvaluator<E> {
    /// Combine purpose-qualified lifecycle and dependency observers.
    pub fn new(lifecycle: LifecycleStatus, dependency: HealthReader<E>) -> Self {
        Self {
            lifecycle,
            dependency: Some(dependency),
            conditions: Arc::new([]),
        }
    }

    /// Narrow [`ReadinessDecision::Ready`] using a synchronous, non-blocking condition check.
    /// Runs within [`Self::decision`] in registration order after dependency checks and before
    /// lifecycle; the first unsatisfied check short-circuits.
    ///
    /// ```
    /// use batter_core::{
    ///     health::{HealthMonitor, HealthPolicy},
    ///     lifecycle::ShutdownHandle,
    ///     readiness::{
    ///         ReadinessCondition, ReadinessDecision, ReadinessEvaluator, ReadinessUnreadyReason,
    ///     },
    /// };
    /// use std::{
    ///     convert::Infallible,
    ///     sync::{Arc, atomic::{AtomicBool, Ordering}},
    ///     time::Duration,
    /// };
    ///
    /// let second = Duration::from_secs(1);
    /// let policy = HealthPolicy::new(second, second, second * 3, second).unwrap();
    /// let monitor = HealthMonitor::new(policy, || async { Ok::<_, Infallible>(()) });
    /// let control = ShutdownHandle::new_unapproved();
    /// let leases_valid = Arc::new(AtomicBool::new(false));
    /// let checked = leases_valid.clone();
    /// let evaluator = ReadinessEvaluator::new(control.status(), monitor.reader())
    ///     .with_condition(ReadinessCondition::new("key-leases")?, move || {
    ///         checked.load(Ordering::Acquire)
    ///     });
    /// // A condition cannot replace a lifecycle reason, whether or not it holds.
    /// for valid in [false, true] {
    ///     leases_valid.store(valid, Ordering::Release);
    ///     assert_eq!(
    ///         evaluator.decision(),
    ///         ReadinessDecision::Unready(ReadinessUnreadyReason::Starting),
    ///     );
    /// }
    /// # Ok::<(), batter_core::readiness::ReadinessConditionError>(())
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use batter_core::readiness::{ReadinessCondition, ReadinessDecision, ReadinessEvaluator};
    ///
    /// fn forced(evaluator: ReadinessEvaluator<std::io::Error>, name: ReadinessCondition) {
    ///     let _ = evaluator.with_condition(name, || ReadinessDecision::Ready);
    /// }
    /// ```
    pub fn with_condition<F>(self, condition: ReadinessCondition, satisfied: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        let Self {
            lifecycle,
            dependency,
            conditions,
        } = self;
        let conditions = conditions
            .iter()
            .cloned()
            .chain([Condition {
                name: condition,
                satisfied: Arc::new(satisfied),
            }])
            .collect();
        Self {
            lifecycle,
            dependency,
            conditions,
        }
    }

    /// Obtain a fresh read-only decision without invoking the dependency probe.
    pub fn decision(&self) -> ReadinessDecision {
        sample_and_classify(
            || {
                let dependency = self
                    .dependency
                    .as_ref()
                    .map_or(DependencyReadiness::Ready, |reader| {
                        reader.snapshot().readiness()
                    });
                observe(dependency, &self.conditions)
            },
            || self.lifecycle.readiness(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observed {
    Ready,
    Dependency(DependencyUnreadyReason),
    Condition(ReadinessCondition),
}

fn observe(dependency: DependencyReadiness, conditions: &[Condition]) -> Observed {
    match dependency {
        DependencyReadiness::Unready(reason) => Observed::Dependency(reason),
        DependencyReadiness::Ready => conditions
            .iter()
            .find(|condition| !(condition.satisfied)())
            .map_or(Observed::Ready, |condition| {
                Observed::Condition(condition.name)
            }),
    }
}

fn sample_and_classify<O, L>(observe: O, lifecycle: L) -> ReadinessDecision
where
    O: FnOnce() -> Observed,
    L: FnOnce() -> LifecycleReadiness,
{
    let observed = observe();
    classify(lifecycle(), observed)
}

const fn classify(lifecycle: LifecycleReadiness, observed: Observed) -> ReadinessDecision {
    match lifecycle {
        LifecycleReadiness::Starting => {
            ReadinessDecision::Unready(ReadinessUnreadyReason::Starting)
        }
        LifecycleReadiness::Ready => match observed {
            Observed::Ready => ReadinessDecision::Ready,
            Observed::Dependency(reason) => {
                ReadinessDecision::Unready(ReadinessUnreadyReason::Dependency(reason))
            }
            Observed::Condition(condition) => {
                ReadinessDecision::Unready(ReadinessUnreadyReason::Condition(condition))
            }
        },
        LifecycleReadiness::Draining => {
            ReadinessDecision::Unready(ReadinessUnreadyReason::Draining)
        }
        LifecycleReadiness::Stopped => ReadinessDecision::Unready(ReadinessUnreadyReason::Stopped),
    }
}

#[cfg(test)]
mod tests;
