//! Owned dependency health sampling with read-only, time-bounded observations.
//! Use [`HealthMonitor::register_in`] for supervised probes or [`HealthMonitor::run`] directly.
//! Separate from lifecycle readiness; [`crate::readiness::ReadinessEvaluator`] combines both.
//!
//! ```no_run
//! use batter_core::{health::{HealthMonitor, HealthPolicy, HealthReader},
//!     startup::ProtectedStartupScope};
//! use std::{convert::Infallible, time::Duration};
//! # fn register(scope: &mut ProtectedStartupScope)
//! #     -> Result<HealthReader<Infallible>, batter_core::BoxError> {
//! let policy = HealthPolicy::new(
//!     Duration::from_secs(1), Duration::from_secs(2),
//!     Duration::from_secs(4), Duration::from_secs(1),
//! )?;
//! Ok(HealthMonitor::new(policy, || async {
//!     // Replace with a native dependency probe, including its acquisition.
//!     Ok::<_, Infallible>(())
//! }).register_in(scope, "dependency.health")?)
//! # }
//! ```

mod observation;
mod policy;

pub use observation::{
    DependencyReadiness, DependencyUnreadyReason, HealthReader, HealthSnapshot, HealthStatus,
    ProbeObservation, ProbeOutcome,
};
pub use policy::HealthPolicy;

use crate::{
    RegistrationError,
    lifecycle::{ComponentExit, ComponentStartup, ShutdownSignal},
    registration::RegistrationTarget,
};
use observation::Publication;
use std::{future::Future, sync::Arc};
use tokio::time::{Instant, sleep_until};

/// Sole dependency-health writer and probe factory; construction is inert and spawns no tasks.
/// Dropping this owner immediately marks all readers `Stopped`.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::health::{HealthMonitor, HealthPolicy};
/// use std::convert::Infallible;
/// fn discarded(policy: HealthPolicy) {
///     HealthMonitor::new(policy, || async { Ok::<_, Infallible>(()) });
/// }
/// ```
#[must_use = "register or run the monitor; dropping it marks every reader Stopped"]
pub struct HealthMonitor<F, E> {
    policy: HealthPolicy,
    probe: F,
    publication: Arc<Publication<E>>,
}

impl<F, E> HealthMonitor<F, E> {
    /// Create a health writer without invoking `probe` or spawning a task.
    /// The factory supplies the full probe future; do not detach background work from it.
    pub fn new<Fut>(policy: HealthPolicy, probe: F) -> Self
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), E>>,
    {
        Self {
            policy,
            probe,
            publication: Arc::new(Publication::new(policy.maximum_age())),
        }
    }

    /// Clone read-only access without prolonging writer ownership.
    pub fn reader(&self) -> HealthReader<E> {
        HealthReader::new(self.publication.clone())
    }

    /// Register this monitor as a supervised component and return a read-only reader.
    /// Validates `name` before invoking `probe`; startup ack happens on the first live poll.
    ///
    /// ```
    /// use batter_core::{
    ///     health::{HealthMonitor, HealthPolicy, HealthReader},
    ///     startup::ProtectedStartupScope,
    /// };
    /// use std::{convert::Infallible, time::Duration};
    ///
    /// fn register(scope: &mut ProtectedStartupScope)
    ///     -> Result<HealthReader<Infallible>, batter_core::BoxError>
    /// {
    ///     let second = Duration::from_secs(1);
    ///     let policy = HealthPolicy::new(second, second, second * 3, second)?;
    ///     Ok(HealthMonitor::new(policy, || async { Ok::<_, Infallible>(()) })
    ///         .register_in(scope, "dependency.health")?)
    /// }
    /// ```
    pub fn register_in<T, Fut>(
        self,
        target: &mut T,
        name: &'static str,
    ) -> Result<HealthReader<E>, RegistrationError>
    where
        T: RegistrationTarget + ?Sized,
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Send + Sync + 'static,
    {
        let reader = self.reader();
        target
            .registration()
            .register(name, move |startup| async move {
                Ok(self.run_registered(startup).await)
            })?;
        Ok(reader)
    }

    /// Sample sequentially under `policy` budgets until `shutdown`, then mark readers `Stopped`.
    /// Probe panics propagate; active probes are dropped on drain/timeout without preemption.
    pub async fn run<Fut>(self, shutdown: ShutdownSignal)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), E>>,
    {
        crate::scoped_dispatch::scope(self.run_inner(shutdown)).await;
    }

    async fn run_registered<Fut>(self, startup: ComponentStartup) -> ComponentExit
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), E>>,
    {
        if stopping(startup.shutdown()) {
            return startup.abandon();
        }
        let running = startup.acknowledge_started();
        crate::scoped_dispatch::scope(self.run_inner(running.signal())).await;
        running.stopped()
    }

    async fn run_inner<Fut>(mut self, shutdown: ShutdownSignal)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), E>>,
    {
        if stopping(&shutdown) {
            return;
        }
        loop {
            if stopping(&shutdown) {
                return;
            }
            let Some(observation) = sample(&mut self.probe, &shutdown, self.policy).await else {
                return;
            };
            // sample has destroyed its owned future before this check. A drain
            // requested by that destruction cannot publish a later success.
            if stopping(&shutdown) {
                return;
            }
            self.publication.publish(observation);
            let next = Instant::now() + self.policy.probe_delay();
            tokio::select! {
                biased;
                _ = shutdown.draining() => return,
                _ = shutdown.cancelled() => return,
                _ = sleep_until(next) => {},
            }
        }
    }
}

impl<F, E> Drop for HealthMonitor<F, E> {
    fn drop(&mut self) {
        self.publication.stop();
    }
}

fn stopping(shutdown: &ShutdownSignal) -> bool {
    shutdown.is_draining() || shutdown.is_cancelled()
}

async fn sample<F, Fut, E>(
    probe: &mut F,
    shutdown: &ShutdownSignal,
    policy: HealthPolicy,
) -> Option<ProbeObservation<E>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    let deadline = Instant::now() + policy.probe_budget();
    // Even factory invocation is inside the selected work branch: an already
    // observed drain/timeout invokes no application factory.
    let work = async { probe().await };
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = shutdown.draining() => None,
        _ = shutdown.cancelled() => None,
        _ = sleep_until(deadline) => Some(ProbeObservation::new(Instant::now(), ProbeOutcome::TimedOut)),
        result = &mut work => {
            let completed_at = Instant::now();
            let outcome = if completed_at >= deadline {
                ProbeOutcome::TimedOut
            } else {
                match result {
                    Ok(()) => ProbeOutcome::Succeeded,
                    Err(error) => ProbeOutcome::Failed(Arc::new(error)),
                }
            };
            Some(ProbeObservation::new(completed_at, outcome))
        },
    }
}
