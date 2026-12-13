use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use runledger_core::jobs::{JobCompletion, JobContext, JobDeadLetterInfo, JobFailure, JobType};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

use super::{
    JobHandler, JobLeaseReapedEvent, JobLifecycleObserver, JobLifecycleObservers, JobRegistry,
};

pub(crate) const HOOK_JOB_TYPE: &str = "jobs.test.reaper.hook.identity";

type Delivery = (JobContext, JobDeadLetterInfo);

enum TerminalHook {
    Record(mpsc::UnboundedSender<Delivery>),
    Wait(Arc<HookGate>),
}

impl TerminalHook {
    fn registry(self) -> JobRegistry {
        let mut registry = JobRegistry::new();
        registry.register(self);
        registry
    }
}

#[async_trait::async_trait]
impl JobHandler for TerminalHook {
    fn job_type(&self) -> JobType<'static> {
        JobType::new(HOOK_JOB_TYPE)
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        Ok(JobCompletion::success())
    }

    async fn on_dead_letter(
        &self,
        context: JobContext,
        _payload: Value,
        dead_letter: JobDeadLetterInfo,
    ) {
        match self {
            Self::Record(tx) => tx
                .send((context, dead_letter))
                .expect("test receives every delivery"),
            Self::Wait(gate) => {
                gate.starts.fetch_add(1, Ordering::SeqCst);
                gate.started.notify_one();
                gate.release.notified().await;
                gate.completions.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

pub(crate) fn recording_registry() -> (JobRegistry, mpsc::UnboundedReceiver<Delivery>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (TerminalHook::Record(tx).registry(), rx)
}

#[derive(Default)]
pub(super) struct HookGate {
    starts: AtomicUsize,
    pub(super) started: Notify,
    release: Notify,
    completions: AtomicUsize,
}

impl HookGate {
    pub(super) fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    pub(super) fn release(&self) {
        self.release.notify_one();
    }

    pub(super) fn completions(&self) -> usize {
        self.completions.load(Ordering::SeqCst)
    }
}

pub(super) fn controlled_registry() -> (JobRegistry, Arc<HookGate>) {
    let gate = Arc::new(HookGate::default());
    (TerminalHook::Wait(gate.clone()).registry(), gate)
}

#[derive(Default)]
pub(super) struct PendingObserver {
    started: Notify,
    starts: AtomicUsize,
    active: AtomicUsize,
}

impl PendingObserver {
    pub(super) fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    pub(super) fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    pub(super) async fn wait_for_starts(&self, count: usize) {
        while self.starts() < count {
            self.started.notified().await;
        }
    }
}

struct ActiveCallback<'a>(&'a AtomicUsize);

impl Drop for ActiveCallback<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl JobLifecycleObserver for PendingObserver {
    async fn on_job_lease_reaped(&self, _event: JobLeaseReapedEvent) {
        self.active.fetch_add(1, Ordering::SeqCst);
        let _guard = ActiveCallback(&self.active);
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        pending::<()>().await;
    }
}

pub(super) fn pending_observer() -> (JobLifecycleObservers, Arc<PendingObserver>) {
    let observer = Arc::new(PendingObserver::default());
    (
        JobLifecycleObservers::from_arc_observers(vec![observer.clone()]),
        observer,
    )
}
