use super::{Diagnostics, ServiceCompletion, ServiceObserver, ServiceOwner, driver};
use crate::{
    lifecycle::ReadinessProgress,
    scoped_dispatch::ScopedOutput,
    startup::{Initializer, ScopedStartup},
};
use std::fmt;
use tokio::{sync::oneshot, time::Instant};

/// Why this service never reached its first ready state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ServiceReadinessError {
    /// The absolute readiness deadline elapsed before the Ready transition.
    #[error("service readiness deadline exceeded")]
    DeadlineExceeded,
    /// Startup failed or drain/stop began before readiness.
    #[error("service stopped before becoming ready")]
    StoppedBeforeReady,
}

pub(super) fn readiness_result(progress: ReadinessProgress) -> Result<(), ServiceReadinessError> {
    match progress {
        ReadinessProgress::Ready => Ok(()),
        ReadinessProgress::DeadlineExceeded => Err(ServiceReadinessError::DeadlineExceeded),
        ReadinessProgress::Stopped | ReadinessProgress::Pending(_) => {
            Err(ServiceReadinessError::StoppedBeforeReady)
        }
    }
}

/// Start a protected service with typed output and optional absolute readiness deadline.
/// Expiry before readiness requests drain (`DeadlineExceeded`). Consume the returned
/// handle via [`StartingService::into_ready`] or drop it to request drain.
///
/// ```no_run
/// use batter_core::{cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor},
///     operation::OperationOwner, service::{self, NoDiagnostics}, startup::Startup};
/// use std::time::Duration;
/// # async fn example() -> Result<(), batter_core::BoxError> {
/// let second = Duration::from_secs(1);
/// let cleanup = CleanupBudget::new(second, second, second)?;
/// let process = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
/// let deadline = tokio::time::Instant::now() + second;
/// let startup = Startup::protected(process, OperationOwner::new(second)?.into_context(),
///     cleanup, async |scope| {
///         scope.registration().register("worker", |startup| async {
///             let running = startup.acknowledge_started();
///             running.draining().await;
///             Ok(running.stopped())
///         })?;
///         Ok::<_, batter_core::RegistrationError>(42_u16)
///     });
/// let starting = service::start_with_readiness(startup, NoDiagnostics, Some(deadline));
/// let (owner, output) = starting.into_ready().await?;
/// assert_eq!(output, 42);
/// owner.request_shutdown();
/// let completion = owner.wait().await;
/// assert!(completion.readiness().is_ok());
/// # Ok(()) }
/// ```
pub fn start_with_readiness<F, E, D>(
    startup: ScopedStartup<F>,
    diagnostics: D,
    deadline: Option<Instant>,
) -> StartingService<E, D::Report, F::Output>
where
    F: Initializer<E>,
    E: Send + Sync + 'static,
    D: Diagnostics,
{
    driver::launch(startup, diagnostics, deadline)
}

/// Sole service and startup-output owner; dropping it requests drain without running
/// cleanup in `Drop`. A cancelled borrow of `into_ready()` remains resumable.
#[must_use = "consume into_ready to claim startup output; dropping requests drain"]
pub struct StartingService<E, R, T> {
    pub(super) owner: ServiceOwner<E, R>,
    pub(super) output: oneshot::Receiver<ScopedOutput<T>>,
}

impl<E, R, T> StartingService<E, R, T> {
    /// Observe readiness and eventual completion without retaining ownership.
    pub fn observer(&self) -> ServiceObserver<E, R> {
        self.owner.observer()
    }

    /// Request drain while preserving the output owner and completion observer.
    pub fn request_shutdown(&self) {
        self.owner.request_shutdown();
    }

    /// Consume to claim the `ServiceOwner` and startup output after first readiness.
    /// On failure, awaits full service and diagnostic settlement before returning the error.
    ///
    /// ```compile_fail,E0382
    /// # async fn once(starting: batter_core::service::StartingService<(), (), u16>) {
    /// let first = starting.into_ready().await;
    /// let second = starting.into_ready().await;
    /// # }
    /// ```
    pub async fn into_ready(self) -> Result<(ServiceOwner<E, R>, T), ServiceStartError<E, R>> {
        let Self { owner, output } = self;
        match output.await {
            Ok(value) => Ok((owner, value.into_inner())),
            Err(_) => Err(ServiceStartError {
                completion: owner.wait().await,
            }),
        }
    }
}

/// Startup output could not be delivered. Readiness, service, and diagnostic
/// outcomes remain independent; inspect all of them through `completion()`.
pub struct ServiceStartError<E, R> {
    completion: ServiceCompletion<E, R>,
}

impl<E, R> ServiceStartError<E, R> {
    /// Full retained completion, including any cleanup or diagnostic failure.
    pub fn completion(&self) -> &ServiceCompletion<E, R> {
        &self.completion
    }
}

impl<E, R> fmt::Debug for ServiceStartError<E, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServiceStartError")
    }
}

impl<E, R> fmt::Display for ServiceStartError<E, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("service startup output unavailable; completion retained")
    }
}

impl<E: 'static, R: 'static> std::error::Error for ServiceStartError<E, R> {}
