mod drive;
mod report;

pub use report::{
    ManagedFailure, ManagedInitialization, ManagedObserver, ManagedOutcome, ManagedRecord,
    SettlementEvidence,
};

use super::{Component, ComponentExit, ComponentFuture, RegisteredComponent, ShutdownBudget};
use crate::{BoxError, operation::OperationContext};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::Instant;

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

pub(super) async fn freeze(
    observers: Vec<(&'static str, ManagedObserver)>,
    coordinator: &super::LifecycleCoordinator,
    allowance: Duration,
) -> Vec<ManagedRecord> {
    let mut records = Vec::with_capacity(observers.len());
    for (name, observer) in observers {
        observer
            .until(coordinator.shared.phase_elapsed(allowance))
            .await;
        records.push(ManagedRecord {
            name,
            outcome: observer.snapshot(),
            observer,
        });
    }
    records
}

/// Settlement evidence for a native runtime and all its descendants.
/// Only unknown termination, aborted work, or interrupted callbacks must block cleanup.
pub trait ManagedSettlement: Send + Sync + 'static {
    /// Whether the complete native shutdown succeeded.
    fn is_success(&self) -> bool;

    /// Whether all native dependency users stopped cooperatively. Returning true
    /// is an adapter contract, not something Batter can infer from a wrapper join.
    fn allows_dependency_cleanup(&self) -> bool;
}

/// Portion of the supervisor's shutdown budget delegated to a native runtime.
/// Its abort observation runs inside the parent's cancellation interval.
#[derive(Clone, Copy, Debug)]
pub struct ManagedShutdownBudget {
    graceful: Duration,
    abort: Duration,
}

impl ManagedShutdownBudget {
    /// Maximum native graceful allowance, excluding scheduler delays.
    pub fn graceful(self) -> Duration {
        self.graceful
    }

    /// Maximum native abort/join allowance. Zero allows ready observations only.
    pub fn abort(self) -> Duration {
        self.abort
    }
}

/// Adapter-facing lifecycle hooks for native runtimes (prefer adapter registration helpers).
/// `stop` must be idempotent, only shorten deadlines, and retain the first cause; callbacks
/// run under the owning tracing dispatch and default diagnostics omit their error contents.
pub struct ManagedComponent<R> {
    initialized: BoxFuture<Result<(), BoxError>>,
    stopping: BoxFuture<()>,
    stop: Box<dyn FnMut(Instant) -> Instant + Send>,
    settlement: BoxFuture<R>,
}

impl<R: ManagedSettlement> ManagedComponent<R> {
    /// Bundle initialization, stop observation/control, and full descendant settlement hooks.
    /// Call inside a validated registration factory without spawning native work beforehand.
    ///
    /// ```
    /// use batter_core::{BoxError, cleanup::CleanupBudget, operation::OperationContext,
    ///     lifecycle::{ManagedComponent, ManagedSettlement, ShutdownBudget, Supervisor}};
    /// use std::{future::pending, time::Duration};
    /// struct NativeReport(Result<(), tokio::task::JoinError>);
    /// impl ManagedSettlement for NativeReport {
    ///     fn is_success(&self) -> bool { self.0.is_ok() }
    ///     fn allows_dependency_cleanup(&self) -> bool { self.0.is_ok() }
    /// }
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), BoxError> {
    /// let second = Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let mut supervisor = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
    /// supervisor.register_managed("native", batter_core::operation::OperationOwner::new(second)?.into_context(), |_| {
    ///     let (ack, initialized) = tokio::sync::oneshot::channel();
    ///     let (stop, stopping) = tokio::sync::oneshot::channel();
    ///     let mut stop = Some(stop);
    ///     let child = tokio::spawn(async move {
    ///         let _ = ack.send(()); // Local state is initialized inside its task.
    ///         let _ = stopping.await;
    ///     });
    ///     Ok(ManagedComponent::new(
    ///         async move { initialized.await.map_err(|error| Box::new(error) as BoxError) },
    ///         pending(), move |started| { if let Some(stop) = stop.take() { let _ = stop.send(()); } started },
    ///         async move { NativeReport(child.await) },
    ///     ))
    /// })?;
    /// let running = supervisor.start();
    /// running.status().wait_ready().await.unwrap();
    /// running.shutdown_checked().await?;
    /// # Ok(()) }
    /// ```
    pub fn new<I, N, S, F>(initialized: I, stopping: N, stop: S, settlement: F) -> Self
    where
        I: Future<Output = Result<(), BoxError>> + Send + 'static,
        N: Future<Output = ()> + Send + 'static,
        S: FnMut(Instant) -> Instant + Send + 'static,
        F: Future<Output = R> + Send + 'static,
    {
        Self {
            initialized: Box::pin(initialized),
            stopping: Box::pin(stopping),
            stop: Box::new(stop),
            settlement: Box::pin(settlement),
        }
    }

    fn erase(self) -> ManagedComponent<SettlementEvidence> {
        ManagedComponent {
            initialized: self.initialized,
            stopping: self.stopping,
            stop: self.stop,
            settlement: Box::pin(EraseSettlement {
                future: self.settlement,
            }),
        }
    }
}

// Do not implement this mapping with an async block consuming the inner future:
// dropping that await temporary could panic before its report is retained.
struct EraseSettlement<R> {
    future: BoxFuture<R>,
}

impl<R: ManagedSettlement> Future for EraseSettlement<R> {
    type Output = SettlementEvidence;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.future.as_mut().poll(cx).map(SettlementEvidence::new)
    }
}

pub(super) struct Registration {
    pub(super) name: &'static str,
    lifecycle: RegisteredComponent,
    context: OperationContext,
    factory: Box<
        dyn FnOnce(ManagedShutdownBudget) -> Result<ManagedComponent<SettlementEvidence>, BoxError>
            + Send,
    >,
}

impl Registration {
    pub(super) fn new<F, R>(
        name: &'static str,
        lifecycle: RegisteredComponent,
        context: OperationContext,
        factory: F,
    ) -> Self
    where
        F: FnOnce(ManagedShutdownBudget) -> Result<ManagedComponent<R>, BoxError> + Send + 'static,
        R: ManagedSettlement,
    {
        Self {
            name,
            lifecycle,
            context,
            factory: Box::new(move |budget| factory(budget).map(ManagedComponent::erase)),
        }
    }

    pub(super) fn prepare(self, budget: ShutdownBudget) -> (Component, ManagedObserver) {
        let Self {
            name,
            lifecycle,
            context,
            factory,
        } = self;
        let registration = PreparedRegistration { context, factory };
        let (publication, completion) = tokio::sync::watch::channel(ManagedOutcome::default());
        let observer = ManagedObserver { completion };
        let waiter = observer.clone();
        let component = Component {
            name,
            class: super::ComponentClass::Ordinary,
            lifecycle,
            factory: Box::new(move |startup, coordinator| {
                Box::pin(async move {
                    drive::start(registration, budget, startup, coordinator, publication);
                    let outcome = waiter.wait().await;
                    if outcome.is_success() {
                        Ok(ComponentExit::managed())
                    } else {
                        Err(Box::new(ManagedTaskFailed) as BoxError)
                    }
                }) as ComponentFuture
            }),
        };
        (component, observer)
    }
}

pub(super) struct PreparedRegistration {
    context: OperationContext,
    factory: Box<
        dyn FnOnce(ManagedShutdownBudget) -> Result<ManagedComponent<SettlementEvidence>, BoxError>
            + Send,
    >,
}

#[derive(Debug, thiserror::Error)]
#[error("managed component failed; inspect retained managed settlement")]
struct ManagedTaskFailed;
