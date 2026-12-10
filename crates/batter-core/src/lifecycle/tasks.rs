use crate::telemetry::record::TaskCategory;

#[cfg(test)]
mod tests;

use super::{
    Component, ComponentClass, LifecycleCoordinator, RegisteredComponent, ShutdownCause,
    TaskOutcome, TaskRecord, managed::ManagedObserver, process, receive_process,
};
use crate::{BoxError, scoped_dispatch};
use std::collections::HashMap;
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};
use tracing::Instrument;

pub(super) struct TaskExit {
    pub(super) result: Result<(), BoxError>,
    pub(super) expected: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Component,
    Support,
    Finite,
}

struct TaskMetadata {
    name: &'static str,
    kind: TaskKind,
    abort: AbortHandle,
}

type TaskResult = Result<(Id, TaskExit), JoinError>;

#[derive(Default)]
pub(super) struct TaskSet {
    set: JoinSet<TaskExit>,
    names: HashMap<Id, TaskMetadata>,
    records: Vec<TaskRecord>,
    completed: u64,
    unsafe_ordinary_exit: bool,
}

impl TaskSet {
    pub(super) fn spawn_component(&mut self, component: Component) {
        let Component {
            name,
            class,
            lifecycle:
                RegisteredComponent {
                    startup,
                    coordinator,
                },
            factory,
        } = component;
        let classification = coordinator.clone();
        let kind = match &class {
            ComponentClass::Ordinary => TaskKind::Component,
            ComponentClass::PeriodicSupport(_) => TaskKind::Support,
        };
        let span = tracing::info_span!(target: "batter", "batter.task", task = name).or_current();
        let abort = self.set.spawn(scoped_dispatch::scope(
            async move {
                let result = factory(startup, coordinator).await.map(|_exit| ());
                let expected = match &class {
                    ComponentClass::PeriodicSupport(obligation) => {
                        classification.shared.is_support_stopping()
                            || (!obligation.assumed() && classification.is_draining())
                    }
                    ComponentClass::Ordinary => classification.is_draining(),
                };
                TaskExit { result, expected }
            }
            .instrument(span),
        ));
        self.names
            .insert(abort.id(), TaskMetadata { name, kind, abort });
    }

    pub(super) fn spawn_process(&mut self, task: process::QueuedProcess) {
        let name = task.name;
        // The future already carries the submitting operation's span and
        // subscriber, independent of the coordinator's tracing context.
        let abort = self.set.spawn(task.future);
        self.names.insert(
            abort.id(),
            TaskMetadata {
                name,
                kind: TaskKind::Finite,
                abort,
            },
        );
    }

    fn sorted_names(&self, keep: impl Fn(&TaskMetadata) -> bool) -> Vec<&'static str> {
        let mut values: Vec<_> = self
            .names
            .values()
            .filter(|entry| keep(entry))
            .map(|entry| entry.name)
            .collect();
        values.sort_unstable();
        values
    }

    fn pending(&self, coordinator: &LifecycleCoordinator) -> bool {
        !self.set.is_empty() || coordinator.shared.has_finite_tasks()
    }

    pub(super) fn unfinished(&self, coordinator: &LifecycleCoordinator) -> bool {
        self.names.values().any(|task| !task.abort.is_finished())
            || coordinator.shared.has_finite_tasks()
    }

    pub(super) fn abort_unfinished(&self) -> Vec<&'static str> {
        let mut requested = Vec::new();
        for task in self.names.values() {
            if !task.abort.is_finished() {
                task.abort.abort();
                requested.push(task.name);
            }
        }
        requested.sort_unstable();
        requested
    }

    fn record(&mut self, result: TaskResult) -> RecordedExit {
        let (id, mut outcome, error) = classify_task_result(result);
        let TaskMetadata { name, kind, .. } = self
            .names
            .remove(&id)
            .expect("every owned task has metadata");
        let finite = kind == TaskKind::Finite;
        if finite && outcome == TaskOutcome::Stopped {
            outcome = TaskOutcome::Completed;
        }
        if kind != TaskKind::Support
            && matches!(outcome, TaskOutcome::Panicked | TaskOutcome::Aborted)
        {
            self.unsafe_ordinary_exit = true;
        }
        let exit = |cause| RecordedExit {
            cause,
            name,
            finite,
            outcome,
        };
        if outcome == TaskOutcome::Completed {
            self.completed = self.completed.saturating_add(1);
            tracing::debug!(target: "batter", task = name, ?outcome, "process task exit observed");
            return exit(None);
        }
        let record = TaskRecord {
            name,
            outcome,
            error,
        };
        record.log_observation();
        self.records.push(record);
        exit(if outcome == TaskOutcome::Stopped {
            None
        } else if finite {
            Some(ShutdownCause::FiniteTaskExit(name))
        } else {
            Some(ShutdownCause::ComponentExit(name))
        })
    }

    fn record_exit(
        &mut self,
        result: TaskResult,
        coordinator: &LifecycleCoordinator,
    ) -> Option<ShutdownCause> {
        let exit = self.record(result);
        if exit.cause.is_some() {
            coordinator.shared.fail_task();
        }
        crate::telemetry::record::task(
            if exit.finite {
                TaskCategory::Process
            } else {
                TaskCategory::Component
            },
            exit.name,
            exit.outcome,
        );
        exit.cause
    }

    pub(super) fn collect_ready(&mut self, coordinator: &LifecycleCoordinator) {
        // This nonblocking API can observe completed tasks even when Tokio's
        // cooperative poll budget is exhausted. Only this coordinator adds to
        // the JoinSet, so harvesting the currently spawned set is bounded.
        while let Some(result) = self.set.try_join_next_with_id() {
            self.record_exit(result, coordinator);
        }
    }

    pub(super) async fn collect_until(
        &mut self,
        queued: &mut Option<process::ProcessQueue>,
        coordinator: &LifecycleCoordinator,
        elapsed: impl std::future::Future<Output = ()>,
    ) {
        self.collect_while(queued, coordinator, elapsed, |_, _| {})
            .await;
    }

    pub(super) async fn drain_phase(
        &mut self,
        queued: &mut Option<process::ProcessQueue>,
        coordinator: &LifecycleCoordinator,
        elapsed: impl std::future::Future<Output = ()>,
        managed: &[(&'static str, ManagedObserver)],
    ) {
        self.collect_while(queued, coordinator, elapsed, |tasks, coordinator| {
            if !coordinator.shared.is_support_stopping()
                && tasks.ordinary_work_settled(coordinator)
                && managed
                    .iter()
                    .all(|(_, observer)| observer.snapshot().allows_dependency_cleanup())
            {
                coordinator.shared.close_support();
            }
        })
        .await;
    }

    async fn collect_while(
        &mut self,
        queued: &mut Option<process::ProcessQueue>,
        coordinator: &LifecycleCoordinator,
        elapsed: impl std::future::Future<Output = ()>,
        mut each: impl FnMut(&Self, &LifecycleCoordinator),
    ) {
        tokio::pin!(elapsed);
        loop {
            each(self, coordinator);
            if !self.pending(coordinator) {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut elapsed => break,
                _ = self.next_exit(coordinator), if !self.is_empty() => {}
                Some(task) = receive_process(queued) => self.spawn_process(task),
            }
        }
        self.collect_ready(coordinator);
    }

    fn ordinary_work_settled(&self, coordinator: &LifecycleCoordinator) -> bool {
        !self.unsafe_ordinary_exit
            && !self
                .names
                .values()
                .any(|task| task.kind != TaskKind::Support)
            && !coordinator.shared.has_finite_tasks()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    // Join and record in the same poll, before the coordinator sees a cause.
    // Cancelling a pending wait cannot discard a consumed task result.
    pub(super) async fn next_exit(
        &mut self,
        coordinator: &LifecycleCoordinator,
    ) -> Option<ShutdownCause> {
        let result = self.set.join_next_with_id().await?;
        self.record_exit(result, coordinator)
    }

    pub(super) fn finish(self) -> TaskSummary {
        let unjoined = self.sorted_names(|_| true);
        // Finite labels are a separate vocabulary that may repeat and may
        // match a registered component, so component-scoped reconciliation
        // cannot use the combined diagnostic list.
        let unjoined_components = self.sorted_names(|entry| entry.kind != TaskKind::Finite);
        let unsafe_exit = !unjoined.is_empty()
            || self.records.iter().any(|record| {
                matches!(record.outcome, TaskOutcome::Panicked | TaskOutcome::Aborted)
            });
        TaskSummary {
            records: self.records,
            completed: self.completed,
            unjoined,
            unjoined_components,
            unsafe_exit,
        }
    }
}

pub(super) struct TaskSummary {
    pub(super) records: Vec<TaskRecord>,
    pub(super) completed: u64,
    pub(super) unjoined: Vec<&'static str>,
    pub(super) unjoined_components: Vec<&'static str>,
    pub(super) unsafe_exit: bool,
}

fn classify_task_result(result: TaskResult) -> (Id, TaskOutcome, Option<BoxError>) {
    match result {
        Ok((
            id,
            TaskExit {
                result: Ok(()),
                expected,
            },
        )) => (
            id,
            if expected {
                TaskOutcome::Stopped
            } else {
                TaskOutcome::UnexpectedExit
            },
            None,
        ),
        Ok((
            id,
            TaskExit {
                result: Err(error), ..
            },
        )) => (id, TaskOutcome::Failed, Some(error)),
        Err(error) => {
            let outcome = if error.is_panic() {
                TaskOutcome::Panicked
            } else {
                TaskOutcome::Aborted
            };
            (error.id(), outcome, Some(Box::new(error) as BoxError))
        }
    }
}

struct RecordedExit {
    cause: Option<ShutdownCause>,
    name: &'static str,
    finite: bool,
    outcome: TaskOutcome,
}
