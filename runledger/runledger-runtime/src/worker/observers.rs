use std::future::Future;
use std::sync::Arc;

use crate::settlement::{SharedJoin, TaskRegistry, TaskSet};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Duration, timeout};
use tracing::{Instrument, error, info, warn};
use uuid::Uuid;

use crate::observer::{
    JobCompletionPersistFailedEvent, JobContinuedEvent, JobFailedEvent, JobLeaseLostEvent,
    JobLifecycleObservers, JobRunningEvent, JobSucceededEvent, ObservedJob,
};

#[cfg(test)]
const TERMINAL_OBSERVER_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(not(test))]
// Allow one observer timeout for a same-job running callback to settle, then a
// separate observer timeout for terminal callback delivery.
const TERMINAL_OBSERVER_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const TERMINAL_OBSERVER_ABORT_DRAIN_TIMEOUT: Duration = Duration::from_millis(100);
#[cfg(not(test))]
const TERMINAL_OBSERVER_ABORT_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const WORKER_OBSERVER_TASK_MAX_CONCURRENCY: usize = 64;

#[derive(Clone)]
pub(super) enum TerminalObserverTasks {
    #[cfg(test)]
    Detached,
    Owned {
        tasks: Arc<AsyncMutex<TaskSet<()>>>,
        max_in_flight: usize,
        registry: TaskRegistry,
    },
}

impl TerminalObserverTasks {
    #[cfg(test)]
    pub(super) fn detached() -> Self {
        Self::Detached
    }

    pub(super) fn with_registry(registry: TaskRegistry) -> Self {
        Self::owned(registry, WORKER_OBSERVER_TASK_MAX_CONCURRENCY)
    }

    fn owned(registry: TaskRegistry, max_in_flight: usize) -> Self {
        let tasks = TaskSet::with_registry(registry.clone(), "terminal_observer");
        Self::Owned {
            tasks: Arc::new(AsyncMutex::new(tasks)),
            max_in_flight,
            registry,
        }
    }

    pub(super) fn registry(&self) -> TaskRegistry {
        match self {
            #[cfg(test)]
            Self::Detached => TaskRegistry::default(),
            Self::Owned { registry, .. } => registry.clone(),
        }
    }

    #[cfg(test)]
    pub(super) fn owned_with_max_concurrency(max_in_flight: usize) -> Self {
        Self::owned(TaskRegistry::default(), max_in_flight)
    }

    #[cfg(test)]
    pub(super) async fn spawn_terminal<F>(&self, future: F, job: &JobObserverLogContext) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_terminal_if_admitted(job, || future).await
    }

    async fn spawn_terminal_if_admitted<F, Fut>(
        &self,
        job: &JobObserverLogContext,
        future: F,
    ) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        match self {
            #[cfg(test)]
            Self::Detached => {
                drop(tokio::spawn(future()));
                true
            }
            Self::Owned {
                tasks,
                max_in_flight,
                ..
            } => {
                let mut tasks = tasks.lock().await;
                drain_finished_terminal_observer_tasks(&mut tasks);
                if tasks.len() >= *max_in_flight {
                    warn!(
                        observer_task_kind = "terminal",
                        observer_task_cap = *max_in_flight,
                        observer_task_current_count = tasks.len(),
                        observer_task_total_count = tasks.len(),
                        job_id = %job.job_id,
                        job_type = %job.job_type,
                        run_number = job.run_number,
                        attempt = job.attempt,
                        "worker observer task limit reached; dropping best-effort observer task"
                    );
                    return false;
                }
                let _ = tasks.spawn(future());
                true
            }
        }
    }

    pub(super) async fn drain_finished(&self) {
        match self {
            #[cfg(test)]
            Self::Detached => {}
            Self::Owned { tasks, .. } => {
                drain_finished_terminal_observer_tasks(&mut *tasks.lock().await);
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn in_flight_count(&self) -> usize {
        match self {
            Self::Detached => 0,
            Self::Owned { tasks, .. } => tasks.lock().await.len(),
        }
    }

    pub(super) async fn drain_for_shutdown(&self) {
        let tasks = match self {
            #[cfg(test)]
            Self::Detached => return,
            Self::Owned { tasks, .. } => tasks,
        };
        let mut tasks = std::mem::replace(&mut *tasks.lock().await, TaskSet::new());
        drain_terminal_observers_for_shutdown(&mut tasks).await;
    }
}

// Observer join failures log the task id and classification, never the
// `JoinError`, whose Display and Debug include the panic payload.
fn drain_finished_terminal_observer_tasks(tasks: &mut TaskSet<()>) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            error!(
                task_id = %error.id(),
                is_panic = error.is_panic(),
                is_cancelled = error.is_cancelled(),
                "terminal observer task crashed"
            );
        }
    }
}

async fn drain_terminal_observers_for_shutdown(tasks: &mut TaskSet<()>) {
    if tasks.is_empty() {
        return;
    }

    log_terminal_observer_shutdown_drain_start(tasks.len());

    if timeout(
        TERMINAL_OBSERVER_SHUTDOWN_DRAIN_TIMEOUT,
        drain_terminal_observer_tasks(tasks),
    )
    .await
    .is_err()
    {
        abort_remaining_terminal_observers_after_drain_timeout(tasks).await;
    }
}

async fn abort_remaining_terminal_observers_after_drain_timeout(tasks: &mut TaskSet<()>) {
    log_terminal_observer_shutdown_drain_timeout(tasks.len());
    tasks.abort_all();
    log_terminal_observer_abort_drain(
        timeout(
            TERMINAL_OBSERVER_ABORT_DRAIN_TIMEOUT,
            drain_aborted_terminal_observer_tasks(tasks),
        )
        .await,
        tasks.len(),
    );
}

fn log_terminal_observer_shutdown_drain_start(terminal_observer_tasks: usize) {
    info!(
        terminal_observer_tasks,
        timeout_ms = TERMINAL_OBSERVER_SHUTDOWN_DRAIN_TIMEOUT.as_millis(),
        "worker shutdown requested; draining terminal observer tasks"
    );
}

fn log_terminal_observer_shutdown_drain_timeout(remaining_terminal_observer_tasks: usize) {
    warn!(
        remaining_terminal_observer_tasks,
        timeout_ms = TERMINAL_OBSERVER_SHUTDOWN_DRAIN_TIMEOUT.as_millis(),
        "terminal observer tasks did not finish before worker shutdown deadline; aborting"
    );
}

fn log_terminal_observer_abort_drain(
    drain_result: Result<usize, tokio::time::error::Elapsed>,
    remaining_terminal_observer_tasks: usize,
) {
    match drain_result {
        Ok(cancelled_count) => log_terminal_observer_cancelled(cancelled_count),
        Err(_) => log_terminal_observer_abort_timeout(remaining_terminal_observer_tasks),
    }
}

fn log_terminal_observer_cancelled(cancelled_terminal_observer_tasks: usize) {
    if cancelled_terminal_observer_tasks > 0 {
        info!(
            cancelled_terminal_observer_tasks,
            "terminal observer tasks cancelled during worker shutdown"
        );
    }
}

fn log_terminal_observer_abort_timeout(remaining_terminal_observer_tasks: usize) {
    warn!(
        remaining_terminal_observer_tasks,
        timeout_ms = TERMINAL_OBSERVER_ABORT_DRAIN_TIMEOUT.as_millis(),
        "terminal observer abort drain timed out during worker shutdown; dropping unresolved tasks"
    );
}

async fn drain_terminal_observer_tasks(tasks: &mut TaskSet<()>) {
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            error!(
                task_id = %error.id(),
                is_panic = error.is_panic(),
                is_cancelled = error.is_cancelled(),
                "terminal observer task crashed while draining worker shutdown"
            );
        }
    }
}

async fn drain_aborted_terminal_observer_tasks(tasks: &mut TaskSet<()>) -> usize {
    let mut cancelled_count = 0;
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => {
                cancelled_count += 1;
            }
            Err(error) => {
                error!(
                    task_id = %error.id(),
                    is_panic = error.is_panic(),
                    is_cancelled = error.is_cancelled(),
                    "terminal observer task failed after worker shutdown abort"
                );
            }
        }
    }
    cancelled_count
}

pub(super) enum TerminalJobObserverEvent {
    Continued(JobContinuedEvent),
    Succeeded(JobSucceededEvent),
    Failed(JobFailedEvent),
    CompletionPersistFailed(JobCompletionPersistFailedEvent),
    LeaseLost(JobLeaseLostEvent),
}

impl TerminalJobObserverEvent {
    pub(super) fn job(&self) -> &ObservedJob {
        match self {
            Self::Continued(event) => &event.job,
            Self::Succeeded(event) => &event.job,
            Self::Failed(event) => &event.job,
            Self::CompletionPersistFailed(event) => &event.job,
            Self::LeaseLost(event) => &event.job,
        }
    }

    async fn notify(self, observers: &JobLifecycleObservers) {
        match self {
            Self::Continued(event) => observers.job_continued(event).await,
            Self::Succeeded(event) => observers.job_succeeded(event).await,
            Self::Failed(event) => observers.job_failed(event).await,
            Self::CompletionPersistFailed(event) => {
                observers.job_completion_persist_failed(event).await;
            }
            Self::LeaseLost(event) => observers.job_lease_lost(event).await,
        }
    }
}

#[derive(Clone)]
pub(super) struct JobObserverLogContext {
    pub(super) job_id: Uuid,
    pub(super) job_type: String,
    pub(super) run_number: i32,
    pub(super) attempt: i32,
}

impl JobObserverLogContext {
    pub(super) fn from_observed_job(job: &ObservedJob) -> Self {
        Self {
            job_id: job.job_id,
            job_type: job.job_type.to_string(),
            run_number: job.run_number,
            attempt: job.attempt,
        }
    }
}

pub(super) struct JobRunningNotification {
    #[cfg(test)]
    pub(super) handle: Option<SharedJoin<()>>,
    #[cfg(not(test))]
    handle: Option<SharedJoin<()>>,
}

impl JobRunningNotification {
    #[cfg(test)]
    pub(super) fn spawn(observers: JobLifecycleObservers, job: ObservedJob) -> Self {
        Self::spawn_in(observers, job, &TaskRegistry::default())
    }

    pub(super) fn spawn_in(
        observers: JobLifecycleObservers,
        job: ObservedJob,
        registry: &TaskRegistry,
    ) -> Self {
        if observers.is_empty() {
            return Self { handle: None };
        }

        let span = tracing::Span::current();
        let handle = registry.spawn(
            "running_observer",
            async move {
                observers.job_running(JobRunningEvent { job }).await;
            }
            .instrument(span),
        );
        Self {
            handle: Some(handle),
        }
    }

    pub(super) async fn spawn_terminal_observer(
        &mut self,
        terminal_observer_tasks: &TerminalObserverTasks,
        observers: JobLifecycleObservers,
        event: TerminalJobObserverEvent,
    ) {
        if observers.is_empty() {
            return;
        }

        let span = tracing::Span::current();
        let job_log_context = JobObserverLogContext::from_observed_job(event.job());
        if let Some(handle) = self.handle.take_if(|handle| handle.is_finished()) {
            RunningObserverHandle::new(handle, job_log_context.clone())
                .drain()
                .await;
        }
        terminal_observer_tasks
            .spawn_terminal_if_admitted(&job_log_context, || {
                let running_handle = self
                    .handle
                    .take()
                    .map(|handle| RunningObserverHandle::new(handle, job_log_context.clone()));
                async move {
                    if let Some(running_handle) = running_handle {
                        running_handle.drain().await;
                    }
                    event.notify(&observers).await;
                }
                .instrument(span)
            })
            .await;
    }
}

impl Drop for JobRunningNotification {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

struct RunningObserverHandle {
    handle: Option<SharedJoin<()>>,
    job: JobObserverLogContext,
}

impl RunningObserverHandle {
    fn new(handle: SharedJoin<()>, job: JobObserverLogContext) -> Self {
        Self {
            handle: Some(handle),
            job,
        }
    }

    async fn drain(mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let mut guard = RunningObserverJoinGuard::new(handle, self.job.clone());
        let result = (&mut guard.handle).await;
        guard.completed = true;

        if let Err(error) = result {
            log_running_notification_join_error(&self.job, error);
        }
    }
}

impl Drop for RunningObserverHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            warn!(
                job_id = %self.job.job_id,
                job_type = %self.job.job_type,
                run_number = self.job.run_number,
                attempt = self.job.attempt,
                "job running observer task dropped before completion; aborting"
            );
            handle.abort();
        }
    }
}

struct RunningObserverJoinGuard {
    handle: SharedJoin<()>,
    job: JobObserverLogContext,
    completed: bool,
}

impl RunningObserverJoinGuard {
    fn new(handle: SharedJoin<()>, job: JobObserverLogContext) -> Self {
        Self {
            handle,
            job,
            completed: false,
        }
    }
}

impl Drop for RunningObserverJoinGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }

        warn!(
            job_id = %self.job.job_id,
            job_type = %self.job.job_type,
            run_number = self.job.run_number,
            attempt = self.job.attempt,
            "job running observer task dropped before completion; aborting"
        );
        self.handle.abort();
    }
}

// `JoinError` Display and Debug include the panic payload, so worker observer
// diagnostics log only its task id and classification.
fn log_running_notification_join_error(
    job: &JobObserverLogContext,
    error: std::sync::Arc<tokio::task::JoinError>,
) {
    if error.is_panic() {
        log_running_notification_panic(job, &error);
    } else if error.is_cancelled() {
        log_running_notification_cancelled(job, &error);
    } else {
        log_running_notification_join_failure(job, &error);
    }
}

fn log_running_notification_panic(job: &JobObserverLogContext, error: &tokio::task::JoinError) {
    warn!(
        job_id = %job.job_id,
        job_type = %job.job_type,
        run_number = job.run_number,
        attempt = job.attempt,
        task_id = %error.id(),
        is_panic = error.is_panic(),
        is_cancelled = error.is_cancelled(),
        "job running observer task panicked; continuing worker job task"
    );
}

fn log_running_notification_cancelled(job: &JobObserverLogContext, error: &tokio::task::JoinError) {
    warn!(
        job_id = %job.job_id,
        job_type = %job.job_type,
        run_number = job.run_number,
        attempt = job.attempt,
        task_id = %error.id(),
        is_panic = error.is_panic(),
        is_cancelled = error.is_cancelled(),
        "job running observer task was cancelled; continuing worker job task"
    );
}

fn log_running_notification_join_failure(
    job: &JobObserverLogContext,
    error: &tokio::task::JoinError,
) {
    warn!(
        job_id = %job.job_id,
        job_type = %job.job_type,
        run_number = job.run_number,
        attempt = job.attempt,
        task_id = %error.id(),
        is_panic = error.is_panic(),
        is_cancelled = error.is_cancelled(),
        "job running observer task join failed; continuing worker job task"
    );
}

#[cfg(test)]
mod redaction_tests;
