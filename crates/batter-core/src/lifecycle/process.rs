use crate::lifecycle::state::QueueState;

use super::{LifecycleCoordinator, ShutdownSignal, tasks::TaskExit};
use crate::{ConfigurationError, RegistrationError, scoped_dispatch, validation};
use std::{
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tracing::Instrument;

/// Admission is synchronous and bounded: no future or semaphore waiter is
/// created on rejection, and the application factory is never invoked.
#[derive(Debug, thiserror::Error)]
pub enum ProcessAdmissionError {
    /// The coordinator has not started and admission is not permanently closed.
    #[error("process driver has not started")]
    NotRunning,
    /// Application/component readiness has not been acknowledged.
    #[error("process is not ready")]
    NotReady,
    /// Root drain, forced cancellation, task failure, an expired parent scope,
    /// or a closed coordinator queue. Takes precedence over startup errors.
    #[error("process admission is closed")]
    Closed,
    /// Queued plus executing work already consumes the configured capacity.
    #[error("process work capacity is exhausted")]
    Full,
    /// Task names use the same static, sanitized vocabulary as components.
    #[error(transparent)]
    InvalidName(#[from] RegistrationError),
}

/// A validated, nonzero capacity for finite process-owned tasks.
///
/// Capacity covers queued plus executing work. Retaining validation in this
/// value makes [`super::Supervisor::with_process_capacity`] infallible.
///
/// ```
/// use batter_core::lifecycle::{ProcessCapacity, ShutdownBudget, Supervisor};
/// # use batter_core::cleanup::CleanupBudget;
/// # use std::time::Duration;
/// # let second = Duration::from_secs(1);
/// # let budget = ShutdownBudget::new(
/// #     second, second, second,
/// #     CleanupBudget::new(second, second, second)?,
/// # )?;
/// let capacity = ProcessCapacity::new(32)?;
/// let supervisor = Supervisor::with_process_capacity(budget, capacity);
/// assert!(supervisor.process_handle().is_some());
/// # Ok::<(), batter_core::ConfigurationError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessCapacity(usize);

impl ProcessCapacity {
    /// Validate a nonzero capacity within Tokio's supported semaphore range.
    pub fn new(capacity: usize) -> Result<Self, ConfigurationError> {
        if capacity == 0 {
            return Err(ConfigurationError::Zero("process capacity"));
        }
        if capacity > Semaphore::MAX_PERMITS {
            return Err(ConfigurationError::TooLarge("process capacity"));
        }
        Ok(Self(capacity))
    }

    /// Return the validated task count for diagnostics or native handoff.
    pub const fn get(self) -> usize {
        self.0
    }
}

/// A finite task failure that initiates process shutdown.
///
/// Finite task futures return `Result<T, Fatal<E>>`. There is deliberately no
/// `From<E>` conversion, so `?` on an ordinary application error inside a task
/// does not compile: propagating a business failure cannot silently become a
/// process drain. Wrap explicitly with `Fatal(error)` for failures that must
/// stop the process, and keep expected rejections in `T` (for example
/// `T = Result<Value, Denial>`). Debug and Display never format the cause.
///
/// ```compile_fail,E0277
/// use batter_core::lifecycle::ProcessHandle;
/// async fn read() -> Result<u32, std::io::Error> { Ok(1) }
/// fn business_errors_cannot_become_fatal(process: &ProcessHandle) {
///     let _ = process.try_spawn::<_, _, u32, std::io::Error>("read", |_| async {
///         let value = read().await?;
///         Ok(value)
///     });
/// }
/// ```
#[must_use = "a fatal failure initiates process shutdown; return it from the task"]
pub struct Fatal<E>(pub E);

impl<E> Fatal<E> {
    /// Mark an application error as fatal to the process.
    pub fn new(error: E) -> Self {
        Self(error)
    }

    /// Recover the original error.
    pub fn into_inner(self) -> E {
        self.0
    }
}

impl<E> fmt::Debug for Fatal<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("fatal process task failure")
    }
}

impl<E> fmt::Display for Fatal<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("fatal process task failure")
    }
}

impl<E: Error + 'static> Error for Fatal<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// A finite task's typed result. A [`Fatal`] task-level failure initiates
/// process shutdown; put ordinary business rejection inside T (for example
/// T = Result<Value, Denial>).
#[derive(Debug)]
pub enum ProcessTaskError<E: Error + 'static> {
    /// The original error is shared with the process shutdown report.
    /// `Error::source()` exposes E itself, retaining concrete downcasts.
    Failed(Arc<E>),
    /// Panic, abort, or coordinator cancellation prevented a typed result. The
    /// lifecycle report retains the observed JoinError when the driver completes.
    Terminated,
}

impl<E: Error + 'static> fmt::Display for ProcessTaskError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Failed(_) => "process task failed",
            Self::Terminated => "process task terminated without a typed result",
        })
    }
}

impl<E: Error + 'static> Error for ProcessTaskError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error.as_ref()),
            Self::Terminated => None,
        }
    }
}

/// Ownership of a result waiter only. Dropping this value or cancelling `wait`
/// does not cancel the admitted task or release its capacity permit.
pub struct ProcessReceipt<T, E: Error + 'static> {
    result: oneshot::Receiver<Result<T, Arc<E>>>,
}

impl<T, E: Error + 'static> ProcessReceipt<T, E> {
    /// Receive one typed result. The process continues to own the task even if
    /// this future is dropped while waiting.
    pub async fn wait(self) -> Result<T, ProcessTaskError<E>> {
        match self.result.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(ProcessTaskError::Failed(error)),
            Err(_) => Err(ProcessTaskError::Terminated),
        }
    }
}

/// Cloneable bounded admission for finite process-owned tasks. This handle does
/// not keep an owned driver alive and cannot bypass shutdown admission policy.
#[derive(Clone)]
pub struct ProcessHandle {
    coordinator: LifecycleCoordinator,
    permits: Arc<Semaphore>,
    sender: mpsc::Sender<QueuedProcess>,
    published: Arc<Semaphore>,
}

/// A capability belonging to one actively executing admitted task. Descendants
/// may be admitted during drain while this task is active, but never after
/// forced cancellation or a task-level failure. Every child consumes capacity.
/// Escaping/cloning the capability does not prolong the parent's active lifetime.
#[derive(Clone)]
pub struct ProcessScope {
    process: ProcessHandle,
    active: Arc<AtomicBool>,
}

impl ProcessScope {
    /// Read drain/forced-cancellation signals without authority over readiness.
    pub fn signal(&self) -> ShutdownSignal {
        self.process.coordinator.signal()
    }

    /// Submit a bounded descendant under this active ancestor. It has its own
    /// process lifetime; dropping the parent task's receipt cannot cancel it.
    /// Publishing an uncooperative managed exit closes descendant admission,
    /// including before its direct wrapper join is collected.
    pub fn try_spawn<F, Fut, T, E>(
        &self,
        name: &'static str,
        factory: F,
    ) -> Result<ProcessReceipt<T, E>, ProcessAdmissionError>
    where
        F: FnOnce(ProcessScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Fatal<E>>> + Send + 'static,
        T: Send + 'static,
        E: Error + Send + Sync + 'static,
    {
        self.process.submit(name, factory, Some(&self.active))
    }
}

pub(super) struct QueuedProcess {
    pub name: &'static str,
    pub future: Pin<Box<dyn Future<Output = TaskExit> + Send + 'static>>,
}

/// Enqueue happens under the admission lock. Each completed enqueue publishes
/// one receive permit after unlocking. The sole receiver can then enter the
/// native async channel knowing at least one complete entry is available.
pub(super) struct ProcessQueue {
    receiver: mpsc::Receiver<QueuedProcess>,
    published: Arc<Semaphore>,
}

impl ProcessQueue {
    pub(super) async fn recv(&mut self) -> Option<QueuedProcess> {
        let permit = self
            .published
            .acquire()
            .await
            .expect("queue publication stays open");
        // Tokio can yield for cooperation even with a ready item. Keep the
        // permit until receipt so a cancelled select branch returns it.
        let task = self.receiver.recv().await;
        permit.forget();
        task
    }

    /// Forced cancellation has closed admission under the enqueue lock.
    /// Consume every committed entry, including ones whose submitters have
    /// yet to publish their receive permits. No async receiver remains.
    pub(super) fn drain_after_close(mut self, mut take: impl FnMut(QueuedProcess)) {
        while let Ok(task) = self.receiver.try_recv() {
            take(task);
        }
    }
}

impl ProcessHandle {
    pub(super) fn new(
        coordinator: LifecycleCoordinator,
        capacity: ProcessCapacity,
    ) -> (Self, ProcessQueue) {
        let (sender, receiver) = mpsc::channel(capacity.0);
        let published = Arc::new(Semaphore::new(0));
        (
            Self {
                coordinator,
                permits: Arc::new(Semaphore::new(capacity.0)),
                sender,
                published: published.clone(),
            },
            ProcessQueue {
                receiver,
                published,
            },
        )
    }

    /// Submit a finite task after process readiness. Capacity and drain share one
    /// linearization lock. The factory starts only inside a supervisor-owned task.
    ///
    /// The task future returns `Result<T, Fatal<E>>`. `Err(Fatal(error))` is a
    /// process task failure and initiates shutdown; `?` on a plain application
    /// error does not compile inside the task. Expected domain denials belong
    /// in the success value, for example `Ok(Err(denial))`.
    ///
    /// ```
    /// use batter_core::lifecycle::{Fatal, ShutdownCause, ShutdownFailure, Supervisor};
    /// # use batter_core::{BoxError, cleanup::CleanupBudget, lifecycle::ShutdownBudget};
    /// # use std::time::Duration;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), BoxError> {
    /// # let second = Duration::from_secs(1);
    /// # let budget = ShutdownBudget::new(
    /// #     second, second, second,
    /// #     CleanupBudget::new(second, second, second)?,
    /// # )?;
    /// let capacity = batter_core::lifecycle::ProcessCapacity::new(1)?;
    /// let supervisor = Supervisor::with_process_capacity(budget, capacity);
    /// let process = supervisor.process_handle().unwrap();
    /// let running = supervisor.start();
    /// running.status().wait_ready().await.unwrap();
    /// let receipt = process.try_spawn("refresh", |_| async {
    ///     Err::<(), _>(Fatal(std::io::Error::other("refresh failed")))
    /// })?;
    /// assert!(receipt.wait().await.is_err());
    /// let ShutdownFailure::Report(report) = running.wait_checked().await.unwrap_err() else {
    ///     panic!("expected the failed finite task report")
    /// };
    /// assert_eq!(report.cause, ShutdownCause::FiniteTaskExit("refresh"));
    /// # Ok(())
    /// # }
    /// ```
    pub fn try_spawn<F, Fut, T, E>(
        &self,
        name: &'static str,
        factory: F,
    ) -> Result<ProcessReceipt<T, E>, ProcessAdmissionError>
    where
        F: FnOnce(ProcessScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Fatal<E>>> + Send + 'static,
        T: Send + 'static,
        E: Error + Send + Sync + 'static,
    {
        self.submit(name, factory, None)
    }

    fn submit<F, Fut, T, E>(
        &self,
        name: &'static str,
        factory: F,
        ancestor: Option<&Arc<AtomicBool>>,
    ) -> Result<ProcessReceipt<T, E>, ProcessAdmissionError>
    where
        F: FnOnce(ProcessScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Fatal<E>>> + Send + 'static,
        T: Send + 'static,
        E: Error + Send + Sync + 'static,
    {
        // Recorder code is arbitrary: observe rejections only after the
        // admission lock and any rejected captures have been released.
        // Accepted decisions are recorded inside `admit` before the lease.
        let result = self.admit(name, factory, ancestor);
        if let Err(error) = &result {
            crate::telemetry::record::process_rejected(error);
        }
        result
    }

    fn admit<F, Fut, T, E>(
        &self,
        name: &'static str,
        factory: F,
        ancestor: Option<&Arc<AtomicBool>>,
    ) -> Result<ProcessReceipt<T, E>, ProcessAdmissionError>
    where
        F: FnOnce(ProcessScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Fatal<E>>> + Send + 'static,
        T: Send + 'static,
        E: Error + Send + Sync + 'static,
    {
        validation::name(name)?;
        // Capture causality even if the task span is filtered out. Creating a
        // span or looking up its fallback parent may invoke subscriber code,
        // so both must happen outside the admission lock.
        let span =
            tracing::info_span!(target: "batter", "batter.process_task", task = name).or_current();
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        let mut admission = self.coordinator.shared.admission();
        admission.check(
            ancestor.map(Arc::as_ref),
            if self.sender.is_closed() {
                QueueState::Closed
            } else {
                QueueState::Open
            },
        )?;
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| ProcessAdmissionError::Full)?;
        let active = Arc::new(AtomicBool::new(true));
        let scope = ProcessScope {
            process: self.clone(),
            active: active.clone(),
        };
        let (sender, result) = oneshot::channel();
        let coordinator = self.coordinator.clone();
        // This lease is constructed after enqueue succeeds below; no Drop that
        // re-locks admission may run while we still hold the admission lock.
        let (begin, begin_rx) = oneshot::channel::<ActiveTask>();
        let future = Box::pin(scoped_dispatch::with_dispatch(
            async move {
                let lease = begin_rx.await.expect("accepted process task has its lease");
                match factory(scope).await {
                    Ok(value) => {
                        // Finish the active scope before publishing its result so a
                        // waiter on another worker can immediately reuse capacity.
                        drop(lease);
                        let _ = sender.send(Ok(value));
                        TaskExit {
                            result: Ok(()),
                            expected: true,
                        }
                    }
                    Err(Fatal(error)) => {
                        coordinator.shared.fail_task();
                        let error = Arc::new(error);
                        drop(lease);
                        let _ = sender.send(Err(error.clone()));
                        TaskExit {
                            result: Err(Box::new(SharedError(error))),
                            expected: true,
                        }
                    }
                }
            }
            .instrument(span),
            subscriber,
        ));
        if let Err(error) = self.sender.try_send(QueuedProcess { name, future }) {
            // Rejected work owns arbitrary application captures. Their native
            // destructors may request shutdown, so never drop them under our
            // admission lock.
            drop(admission);
            return Err(match error {
                mpsc::error::TrySendError::Full(_) => ProcessAdmissionError::Full,
                mpsc::error::TrySendError::Closed(_) => ProcessAdmissionError::Closed,
            });
        }
        admission.admit_finite();
        drop(admission);
        let lease = ActiveTask {
            coordinator: self.coordinator.clone(),
            active,
            _permit: permit,
        };
        // Accepted work already belongs to the supervisor. Even if recorder
        // code unwinds, deliver its lease rather than stranding the task/count.
        let start = ProcessStart(Some((begin, lease)));
        self.published.add_permits(1);
        // On the normal path admission recording still precedes task execution.
        crate::telemetry::record::process_admitted();
        drop(start);
        Ok(ProcessReceipt { result })
    }
}

struct ProcessStart(Option<(oneshot::Sender<ActiveTask>, ActiveTask)>);

impl Drop for ProcessStart {
    fn drop(&mut self) {
        if let Some((begin, lease)) = self.0.take() {
            // If the coordinator already dropped the queued future, send drops
            // the lease and releases its count and capacity instead.
            let _ = begin.send(lease);
        }
    }
}

struct ActiveTask {
    coordinator: LifecycleCoordinator,
    active: Arc<AtomicBool>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for ActiveTask {
    fn drop(&mut self) {
        self.coordinator.shared.finish_finite(&self.active);
    }
}

struct SharedError<E>(Arc<E>);
impl<E> fmt::Debug for SharedError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedProcessError")
    }
}
impl<E> fmt::Display for SharedError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("process task failed")
    }
}
impl<E: Error + 'static> Error for SharedError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_driver_waits_for_publication_and_the_forced_sweep_includes_unpublished_entries() {
        let (sender, receiver) = mpsc::channel(2);
        let published = Arc::new(Semaphore::new(0));
        let mut queue = ProcessQueue {
            receiver,
            published: published.clone(),
        };
        let entry = |name| QueuedProcess {
            name,
            future: Box::pin(std::future::pending()),
        };

        // Hold one send in preparation, then enqueue without publishing.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let reservation = sender.try_reserve().unwrap();
        assert!(std::pin::pin!(queue.recv()).poll(&mut cx).is_pending());
        reservation.send(entry("first"));
        assert!(std::pin::pin!(queue.recv()).poll(&mut cx).is_pending());

        published.add_permits(1);
        assert_eq!(queue.recv().await.unwrap().name, "first");
        sender.try_send(entry("second")).unwrap();
        let mut swept = Vec::new();
        queue.drain_after_close(|task| swept.push(task.name));
        assert_eq!(swept, ["second"]);
        assert!(sender.is_closed());
    }
}
