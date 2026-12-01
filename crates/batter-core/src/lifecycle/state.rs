//! The only owner of lifecycle state transitions and admission decisions.
//!
//! All transitions share one mutex. An atomic snapshot keeps readiness reads
//! available while admission is held; publishing it requires that same guard.
//! Callers cannot write readiness or startup/shutdown flags.

#[cfg(test)]
mod tests;

mod readiness;
pub(crate) use readiness::ReadinessProgress;

use super::{ProcessAdmissionError, Readiness};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

pub(super) struct Shared {
    admission: Mutex<AdmissionState>,
    published_readiness: AtomicU8,
    drain: CancellationToken,
    support_stop: CancellationToken,
    cancel: CancellationToken,
    changed: Notify,
}

/// One pending component-start acknowledgement paired with its lifecycle.
///
/// The token is created only while registering a component, cannot be cloned,
/// and consumes itself when acknowledging. Dropping it deliberately leaves the
/// component pending; only actual initialization may remove that readiness gate.
pub(super) struct PendingComponentStart {
    shared: Arc<Shared>,
}

impl PendingComponentStart {
    pub(super) fn acknowledge(self) {
        self.shared.acknowledge_component_start();
    }
}

struct AdmissionState {
    readiness: Readiness,
    progress: ReadinessProgress,
    supervision: Supervision,
    driver_started: bool,
    ready_requested: bool,
    pending_startups: usize,
    finite_active: usize,
    failed: bool,
    /// Support-through-drain admission closes at its own stopping point, which
    /// is later than ordinary drain and no later than forced cancellation.
    support_closed: bool,
    clock: StopClock,
}

#[derive(Clone, Copy)]
enum StopClock {
    Running,
    Draining {
        started: Instant,
    },
    Forced {
        started: Instant,
        cancelled: Instant,
    },
}

impl StopClock {
    fn started(self) -> Option<Instant> {
        match self {
            Self::Running => None,
            Self::Draining { started } | Self::Forced { started, .. } => Some(started),
        }
    }

    fn cancelled(self) -> Option<Instant> {
        match self {
            Self::Forced { cancelled, .. } => Some(cancelled),
            Self::Running | Self::Draining { .. } => None,
        }
    }

    fn drain(&mut self, since: Instant) {
        let since = since.min(Instant::now());
        match self {
            Self::Running => *self = Self::Draining { started: since },
            Self::Draining { started } | Self::Forced { started, .. } => {
                *started = (*started).min(since)
            }
        }
    }

    fn force(&mut self, now: Instant) {
        match *self {
            Self::Running => {
                *self = Self::Forced {
                    started: now,
                    cancelled: now,
                }
            }
            Self::Draining { started } => {
                *self = Self::Forced {
                    started,
                    cancelled: now,
                }
            }
            Self::Forced { .. } => {}
        }
    }
}

impl AdmissionState {
    fn publish_ready(&mut self) {
        if self.readiness == Readiness::Starting
            && self.ready_requested
            && (self.supervision == Supervision::Standalone || self.driver_started)
            && self.pending_startups == 0
        {
            if !self.progress.may_become_ready() {
                return;
            }
            self.readiness = Readiness::Ready;
            self.progress = ReadinessProgress::Ready;
        }
    }

    fn request_drain(&mut self, started: Instant) {
        self.progress.stop();
        self.clock.drain(started);
        if self.readiness != Readiness::Stopped {
            self.readiness = Readiness::Draining;
        }
    }
}

impl Shared {
    pub(super) fn new(supervision: Supervision) -> Self {
        Self {
            admission: Mutex::new(AdmissionState {
                readiness: Readiness::Starting,
                progress: ReadinessProgress::Pending(None),
                supervision,
                driver_started: false,
                ready_requested: false,
                pending_startups: 0,
                finite_active: 0,
                failed: false,
                support_closed: false,
                clock: StopClock::Running,
            }),
            published_readiness: AtomicU8::new(Readiness::Starting as u8),
            drain: CancellationToken::new(),
            support_stop: CancellationToken::new(),
            cancel: CancellationToken::new(),
            changed: Notify::new(),
        }
    }

    /// The stop time plus the recorded allowance. A tightened stop clock moves
    /// it earlier, never later.
    pub(super) fn abort_deadline(&self) -> Option<Instant> {
        let state = self.lock();
        let Supervision::Driven(allowance) = state.supervision else {
            return None;
        };
        state.clock.started()?.checked_add(allowance)
    }

    fn lock(&self) -> MutexGuard<'_, AdmissionState> {
        self.admission
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn admission(&self) -> Admission<'_> {
        Admission(self.lock())
    }

    pub(super) fn readiness(&self) -> Readiness {
        const STARTING: u8 = Readiness::Starting as u8;
        const READY: u8 = Readiness::Ready as u8;
        const DRAINING: u8 = Readiness::Draining as u8;
        match self.published_readiness.load(Ordering::Acquire) {
            STARTING => Readiness::Starting,
            READY => Readiness::Ready,
            DRAINING => Readiness::Draining,
            _ => Readiness::Stopped,
        }
    }

    // The only snapshot writer. Its argument retains the transition lock.
    fn publish_readiness(&self, state: &MutexGuard<'_, AdmissionState>) {
        self.published_readiness
            .store(state.readiness as u8, Ordering::Release);
    }

    pub(super) fn mark_ready(&self) -> bool {
        {
            let mut state = self.lock();
            if state.ready_requested
                || matches!(state.readiness, Readiness::Draining | Readiness::Stopped)
            {
                return false;
            }
            state.ready_requested = true;
            state.publish_ready();
            self.publish_readiness(&state);
        }
        self.changed.notify_waiters();
        true
    }

    pub(super) fn register_component(self: &Arc<Self>) -> PendingComponentStart {
        self.lock().pending_startups += 1;
        PendingComponentStart {
            shared: self.clone(),
        }
    }

    fn acknowledge_component_start(&self) {
        {
            let mut state = self.lock();
            state.pending_startups = state
                .pending_startups
                .checked_sub(1)
                .expect("component start token must match a pending registration");
            state.publish_ready();
            self.publish_readiness(&state);
        }
        self.changed.notify_waiters();
    }

    pub(super) fn start_driver(&self) {
        {
            let mut state = self.lock();
            state.driver_started = true;
            state.publish_ready();
            self.publish_readiness(&state);
        }
        self.changed.notify_waiters();
    }

    pub(super) fn stop_driver(&self) {
        {
            let mut state = self.lock();
            state.readiness = Readiness::Stopped;
            state.progress.stop();
            self.publish_readiness(&state);
        }
        self.changed.notify_waiters();
    }

    pub(super) fn request(&self) {
        self.request_since(Instant::now());
    }

    pub(super) fn request_since(&self, started: Instant) {
        {
            let mut state = self.lock();
            state.request_drain(started);
            self.publish_readiness(&state);
        }
        // Waking arbitrary application futures must happen outside our mutex.
        self.drain.cancel();
        self.changed.notify_waiters();
    }

    pub(super) fn stop_started(&self) -> Option<Instant> {
        self.lock().clock.started()
    }

    pub(super) fn cancelled_at(&self) -> Option<Instant> {
        self.lock().clock.cancelled()
    }

    pub(super) async fn stop_before(&self, known: Instant) -> Instant {
        self.earlier_than(known, Self::stop_started).await
    }

    /// Wait until the abort deadline is earlier than `known`. Only a stop
    /// clock moving earlier changes it, and every such move notifies.
    pub(super) async fn abort_before(&self, known: Instant) -> Instant {
        self.earlier_than(known, Self::abort_deadline).await
    }

    /// Wait until `read` reports an instant earlier than `known`, reading it
    /// again after each change. The notification is enabled before each read,
    /// so a change between the read and the wait is not missed.
    async fn earlier_than(&self, known: Instant, read: fn(&Self) -> Option<Instant>) -> Instant {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(instant) = read(self).filter(|instant| *instant < known) {
                return instant;
            }
            changed.await;
        }
    }

    pub(super) async fn phase_elapsed(&self, allowance: std::time::Duration) {
        loop {
            let started = self.stop_started().expect("phase wait follows drain");
            let deadline = started.checked_add(allowance).unwrap_or_else(Instant::now);
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => return,
                _ = self.stop_before(started) => {},
            }
        }
    }

    pub(super) fn force_cancel(&self) {
        {
            let mut state = self.lock();
            let now = Instant::now();
            state.request_drain(now);
            // Recorded before the token fires, so whoever observes the
            // cancellation finds when it began.
            state.clock.force(now);
            state.support_closed = true;
            self.publish_readiness(&state);
        }
        self.drain.cancel();
        self.support_stop.cancel();
        self.cancel.cancel();
        self.changed.notify_waiters();
    }

    /// Close support-through-drain admission at its own owned stopping point.
    ///
    /// The flag is set under the transition mutex before the observable token is
    /// cancelled, so no later grant can follow an observed stop. Waking
    /// arbitrary support futures happens outside that mutex.
    pub(super) fn close_support(&self) {
        {
            let mut state = self.lock();
            state.support_closed = true;
        }
        self.support_stop.cancel();
        self.changed.notify_waiters();
    }

    pub(super) async fn support_stopping(&self) {
        self.support_stop.cancelled().await;
    }

    pub(super) fn is_support_stopping(&self) -> bool {
        self.support_stop.is_cancelled()
    }

    /// Grant or reject one periodic invocation under the transition mutex.
    ///
    /// Initial runs are admitted while the process is still `Starting`: this
    /// path is reachable only from a library-owned registered component and
    /// never weakens [`Admission::check`], which still gates public operation
    /// and root process work on `Ready`. No application factory, destructor,
    /// span, subscriber or recorder code runs under the guard: the decision is
    /// a plain value and its caller invokes the run afterwards.
    pub(super) fn admit_periodic(
        &self,
        support: PeriodicRole,
        graceful: std::time::Duration,
    ) -> PeriodicAdmission {
        let support = support == PeriodicRole::Support;
        let state = self.lock();
        if state.clock.cancelled().is_some() || !state.driver_started {
            return PeriodicAdmission::Stopped;
        }
        let draining = matches!(state.readiness, Readiness::Draining | Readiness::Stopped);
        if support {
            if state.support_closed {
                return PeriodicAdmission::Stopped;
            }
        } else if draining || state.failed {
            // An ordinary task failure closes ordinary admission exactly as it
            // closes finite process admission; it does not close initialized
            // support admission while consumers are still draining.
            return PeriodicAdmission::Stopped;
        }
        PeriodicAdmission::Admitted {
            forced_at: draining.then(|| {
                let started = state.clock.started().unwrap_or_else(Instant::now);
                started.checked_add(graceful).unwrap_or(started)
            }),
        }
    }

    pub(super) fn fail_task(&self) {
        self.lock().failed = true;
    }

    pub(super) fn has_finite_tasks(&self) -> bool {
        self.lock().finite_active != 0
    }

    pub(super) fn finish_finite(&self, active: &AtomicBool) {
        {
            let mut state = self.lock();
            active.store(false, Ordering::Release);
            state.finite_active -= 1;
        }
        self.changed.notify_waiters();
    }

    pub(super) async fn wait_ready(&self) -> Result<(), Readiness> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.readiness() {
                Readiness::Ready => return Ok(()),
                Readiness::Starting => notified.await,
                state => return Err(state),
            }
        }
    }

    pub(super) async fn draining(&self) {
        self.drain.cancelled().await;
    }

    pub(super) async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(super) fn operation_token(&self) -> CancellationToken {
        self.cancel.child_token()
    }
}

/// Retains the transition lock through the actual bounded enqueue. There is no
/// mutable access to state outside this module. The driver receives its
/// notification after the guard is released.
pub(super) struct Admission<'a>(MutexGuard<'a, AdmissionState>);

impl Admission<'_> {
    pub(super) fn check(
        &self,
        ancestor: Option<&AtomicBool>,
        queue_closed: QueueState,
    ) -> Result<(), ProcessAdmissionError> {
        let queue_closed = queue_closed == QueueState::Closed;
        let state = &self.0;
        if state.clock.cancelled().is_some()
            || state.failed
            || queue_closed
            || ancestor.is_some_and(|active| !active.load(Ordering::Acquire))
            || (ancestor.is_none()
                && matches!(state.readiness, Readiness::Draining | Readiness::Stopped))
        {
            return Err(ProcessAdmissionError::Closed);
        }
        if !state.driver_started {
            return Err(ProcessAdmissionError::NotRunning);
        }
        if ancestor.is_none() && state.readiness != Readiness::Ready {
            return Err(ProcessAdmissionError::NotReady);
        }
        Ok(())
    }

    pub(super) fn admit_finite(&mut self) {
        self.0.finite_active += 1;
    }
}

/// One periodic invocation decision, taken under the transition mutex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeriodicAdmission {
    /// The run may start. During drain, `forced_at` is the already recorded
    /// global forced-cancellation instant, which also caps this run.
    Admitted { forced_at: Option<Instant> },
    /// The applicable stopping point has already passed.
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Supervision {
    /// Driven by a supervisor with an immutable drain-plus-cancel allowance.
    Driven(std::time::Duration),
    Standalone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeriodicRole {
    Support,
    Ordinary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum QueueState {
    Closed,
    Open,
}
