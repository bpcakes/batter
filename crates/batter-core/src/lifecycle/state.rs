//! The only owner of lifecycle state transitions and admission decisions.
//!
//! All transitions share one mutex. An atomic snapshot keeps readiness reads
//! available while admission is held; publishing it requires that same guard.
//! Callers cannot write readiness or startup/shutdown flags.

#[cfg(test)]
mod tests;

mod readiness;
pub(crate) use readiness::ReadinessProgress;

use super::{AbortDeadline, ProcessAdmissionError, Readiness};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

mod stop_clock;
pub(super) use stop_clock::DeadlineEpoch;
use stop_clock::{StopClock, StopWindow};

mod timer;
use timer::DriverState;
pub(super) use timer::{ClockSample, DriverClock};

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
    driver: DriverState,
    ready_requested: bool,
    pending_startups: usize,
    finite_active: usize,
    failed: bool,
    /// Support-through-drain admission closes at its own stopping point, which
    /// is later than ordinary drain and no later than forced cancellation.
    support_closed: bool,
    stop_clock: StopClock,
}

impl AdmissionState {
    fn publish_ready(&mut self) {
        if self.readiness == Readiness::Starting
            && self.ready_requested
            && (self.supervision == Supervision::Standalone || self.driver.running())
            && self.pending_startups == 0
        {
            if !self.progress.may_become_ready(|| self.driver.sample()) {
                return;
            }
            self.readiness = Readiness::Ready;
            self.progress = ReadinessProgress::Ready;
        }
    }

    /// Returns whether an already observable stop moved to the owner's clock.
    fn bind_driver_timer(&mut self) -> bool {
        let previous = match &self.driver {
            DriverState::PrelaunchStop(timer) => Some(timer),
            DriverState::Unbound => None,
            DriverState::Owned(_) | DriverState::Running(_) => return false,
        };
        let owner = DriverClock::capture();
        let changed = if let Some(previous) = previous.filter(|clock| !clock.shares_domain(&owner))
        {
            self.stop_clock.rebind(previous, &owner);
            true
        } else {
            false
        };
        self.driver = DriverState::Owned(owner);
        changed
    }

    fn request_drain(&mut self, forwarded: Option<Instant>) {
        // The first drain transition already stopped readiness. Only forwarded
        // evidence can tighten its clock on subsequent requests.
        if forwarded.is_none() && self.stop_clock.started().is_some() {
            return;
        }
        let now = self.sample_stop_clock();
        self.request_drain_at(now, forwarded);
    }

    fn sample_stop_clock(&mut self) -> ClockSample {
        if matches!(self.driver, DriverState::Unbound) {
            self.driver = DriverState::PrelaunchStop(DriverClock::capture());
        }
        self.driver.sample()
    }

    fn request_drain_at(&mut self, sample: ClockSample, forwarded: Option<Instant>) {
        self.progress.stop(|| sample);
        let started = match forwarded {
            Some(at) => sample.earliest(ClockSample::Current(at)),
            None => sample,
        };
        if self.stop_clock.tighten(started) {
            self.failed = true;
        }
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
                driver: DriverState::Unbound,
                ready_requested: false,
                pending_startups: 0,
                finite_active: 0,
                failed: false,
                support_closed: false,
                stop_clock: StopClock::default(),
            }),
            published_readiness: AtomicU8::new(Readiness::Starting as u8),
            drain: CancellationToken::new(),
            support_stop: CancellationToken::new(),
            cancel: CancellationToken::new(),
            changed: Notify::new(),
        }
    }

    /// The stop time plus the recorded allowance, bound to this coordinator,
    /// its active clock domain, and its clock-domain epoch.
    pub(super) fn abort_deadline(self: &Arc<Self>) -> Option<AbortDeadline> {
        let state = self.lock();
        let Supervision::Driven(allowance) = state.supervision else {
            return None;
        };
        let window = state.stop_clock.window()?;
        let clock = state.driver.clock()?.clone();
        Some(AbortDeadline::new(
            self.clone(),
            clock,
            window.deadline(allowance)?,
            window.epoch(),
        ))
    }

    pub(super) fn is_current_deadline_epoch(&self, epoch: DeadlineEpoch) -> bool {
        self.lock()
            .stop_clock
            .window()
            .is_some_and(|window| window.epoch() == epoch)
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

    pub(super) fn bind_driver_timer(&self) {
        let changed = self.lock().bind_driver_timer();
        if changed {
            self.changed.notify_waiters();
        }
    }

    pub(super) fn start_driver(&self) -> PhaseTimer {
        // Construct the owner's timer before any readiness transition or task
        // admission. Tokio checks the current runtime and its timer driver here.
        let timer = PhaseTimer::new();
        {
            let mut state = self.lock();
            state.bind_driver_timer();
            state.driver = DriverState::Running(
                state
                    .driver
                    .clock()
                    .expect("launch bound the timer")
                    .clone(),
            );
            state.publish_ready();
            self.publish_readiness(&state);
        }
        self.changed.notify_waiters();
        timer
    }

    pub(super) fn stop_driver(&self) {
        {
            let mut state = self.lock();
            state.readiness = Readiness::Stopped;
            let AdmissionState {
                driver, progress, ..
            } = &mut *state;
            progress.stop(|| driver.sample());
            self.publish_readiness(&state);
        }
        self.changed.notify_waiters();
    }

    pub(super) fn request(&self) {
        self.request_drain(None);
    }

    pub(super) fn request_since(&self, started: Instant) {
        self.request_drain(Some(started));
    }

    fn request_drain(&self, forwarded: Option<Instant>) {
        {
            let mut state = self.lock();
            state.request_drain(forwarded);
            self.publish_readiness(&state);
        }
        // Waking arbitrary application futures must happen outside our mutex.
        self.drain.cancel();
        self.changed.notify_waiters();
    }

    pub(super) fn stop_started(&self) -> Option<Instant> {
        self.lock().stop_clock.started()
    }

    /// Sample both ends on the driver clock. A lower bound cannot establish
    /// a duration for the histogram. Recorder callbacks run after this returns.
    pub(super) fn shutdown_duration(&self) -> Option<std::time::Duration> {
        let state = self.lock();
        let Some(StopWindow::Recorded {
            started: ClockSample::Current(started),
            ..
        }) = state.stop_clock.window()
        else {
            return None;
        };
        match state.driver.sample() {
            ClockSample::Current(end) => Some(end.saturating_duration_since(started)),
            ClockSample::LowerBound(_) => None,
        }
    }

    pub(super) fn record_managed_exit(&self, outcome: &super::ManagedOutcome) {
        let mut state = self.lock();
        if let Some(at) = outcome
            .settlement
            .as_ref()
            .and_then(|e| e.disposition().latest_prior_interruption_at())
            && state.stop_clock.record_prior_interruption(at)
        {
            state.failed = true;
        }
        if outcome.clean_stop_disposition().is_none() {
            state.failed = true;
        }
    }

    pub(super) fn is_forced_cancelled(&self) -> bool {
        self.lock().stop_clock.is_forced()
    }

    #[cfg(test)]
    pub(super) fn cancelled_at(&self) -> Option<Instant> {
        self.lock().stop_clock.cancelled()
    }

    pub(super) fn cancelled_at_on_current_clock(&self) -> Option<Instant> {
        let state = self.lock();
        let clock = state.driver.clock()?;
        if !clock.shares_domain(&DriverClock::capture()) {
            return None;
        }
        state.stop_clock.cancelled()
    }

    /// Wait until the driver-bound stop clock moves earlier than `known`.
    /// Callers only enter after launch has bound the driver clock.
    pub(super) async fn stop_before(&self, known: Instant) -> Instant {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(instant) = self.stop_started().filter(|instant| *instant < known) {
                return instant;
            }
            changed.await;
        }
    }

    /// Wait until [`Self::abort_deadline`] moves earlier on the same clock
    /// domain or rebinds onto the owning driver's clock domain.
    pub(super) async fn abort_deadline_changed(
        self: &Arc<Self>,
        known: &AbortDeadline,
    ) -> AbortDeadline {
        debug_assert!(
            known.belongs_to(self),
            "abort deadline must belong to the waited coordinator"
        );
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(current) = self.abort_deadline()
                && (current.epoch() != known.epoch() || current.raw_instant() < known.raw_instant())
            {
                return current;
            }
            changed.await;
        }
    }

    pub(super) fn force_cancel(&self) {
        {
            let mut state = self.lock();
            if !state.stop_clock.is_forced() {
                let now = state.sample_stop_clock();
                if state.stop_clock.started().is_none() {
                    state.request_drain_at(now, None);
                }
                state.stop_clock.force(now);
            }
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
        if state.stop_clock.is_forced() || !state.driver.running() {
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
                let started = state.stop_clock.started().unwrap_or_else(Instant::now);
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

/// One Tokio timer wheel registration follows the coordinator through every
/// phase, including when a caller-owned future resumes on a different runtime.
pub(super) struct PhaseTimer(std::pin::Pin<Box<tokio::time::Sleep>>);

impl PhaseTimer {
    fn new() -> Self {
        Self(Box::pin(tokio::time::sleep(std::time::Duration::ZERO)))
    }

    pub(super) async fn elapsed(&mut self, shared: &Shared, allowance: std::time::Duration) {
        loop {
            let window = shared
                .lock()
                .stop_clock
                .window()
                .expect("phase wait follows drain");
            let StopWindow::Recorded { started, .. } = window else {
                return;
            };
            let started = started.lower_bound();
            let Some(deadline) = window.deadline(allowance) else {
                return;
            };
            self.0.as_mut().reset(deadline);
            tokio::select! {
                biased;
                _ = self.0.as_mut() => return,
                _ = shared.stop_before(started) => {},
            }
        }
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
        if state.stop_clock.is_forced()
            || state.failed
            || queue_closed
            || ancestor.is_some_and(|active| !active.load(Ordering::Acquire))
            || (ancestor.is_none()
                && matches!(state.readiness, Readiness::Draining | Readiness::Stopped))
        {
            return Err(ProcessAdmissionError::Closed);
        }
        if !state.driver.running() {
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
