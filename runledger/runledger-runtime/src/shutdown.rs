use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::sleep;

mod clock;
pub(crate) use clock::CapturedClock;

#[derive(Clone)]
pub(crate) struct ShutdownSignal {
    clock: CapturedClock,
    shutdown_tx: watch::Sender<bool>,
    startup: Option<crate::startup::Initialization>,
    state: Arc<Mutex<ShutdownState>>,
}

#[derive(Clone, Copy)]
enum EnclosingClock {
    Absent,
    Since(tokio::time::Instant),
}

#[derive(Clone, Copy)]
enum ObservedStop {
    At(tokio::time::Instant),
    Unsampled { lower_bound: tokio::time::Instant },
}

impl ObservedStop {
    fn earliest(self, other: Self) -> Self {
        match (self, other) {
            (Self::At(a), Self::At(b)) => Self::At(a.min(b)),
            (Self::Unsampled { lower_bound }, Self::At(at))
            | (Self::At(at), Self::Unsampled { lower_bound }) => Self::Unsampled {
                lower_bound: lower_bound.min(at),
            },
            (Self::Unsampled { lower_bound: a }, Self::Unsampled { lower_bound: b }) => {
                Self::Unsampled {
                    lower_bound: a.min(b),
                }
            }
        }
    }

    fn acknowledged(self) -> tokio::time::Instant {
        match self {
            Self::At(at) => at,
            Self::Unsampled { lower_bound } => lower_bound,
        }
    }

    #[cfg(test)]
    fn sampled(self) -> Option<tokio::time::Instant> {
        match self {
            Self::At(at) => Some(at),
            Self::Unsampled { .. } => None,
        }
    }
}

struct ShutdownRequest {
    // Earliest observed stop (or conservative lower bound after an unsampled stop)
    // acknowledged to the enclosing supervisor.
    observed_at: ObservedStop,
    // A failed owner-clock sample on the first request requires an earlier local deadline.
    allowance_started_at: tokio::time::Instant,
    enclosing: EnclosingClock,
    cause: crate::RuntimeShutdownCause,
}

impl ShutdownRequest {
    fn native(
        sampled_at: Option<tokio::time::Instant>,
        captured_at: tokio::time::Instant,
        cause: crate::RuntimeShutdownCause,
    ) -> Self {
        let observed_at = match sampled_at {
            Some(at) => ObservedStop::At(at),
            None => ObservedStop::Unsampled {
                lower_bound: captured_at,
            },
        };
        Self {
            observed_at,
            allowance_started_at: observed_at.acknowledged(),
            enclosing: EnclosingClock::Absent,
            cause,
        }
    }

    fn enclosing(
        forwarded: tokio::time::Instant,
        sampled_at: Option<tokio::time::Instant>,
        captured_at: tokio::time::Instant,
    ) -> Self {
        // A live sample can clamp a future input. Capture only bounds an initial deadline.
        let started_at = sampled_at.map_or(forwarded, |now| forwarded.min(now));
        Self {
            observed_at: ObservedStop::At(started_at),
            allowance_started_at: forwarded.min(sampled_at.unwrap_or(captured_at)),
            enclosing: EnclosingClock::Since(started_at),
            cause: crate::RuntimeShutdownCause::Requested,
        }
    }
}

#[derive(Default)]
struct ShutdownState {
    request: Option<ShutdownRequest>,
    signal_error: Option<crate::RuntimeShutdownSignalError>,
    signal_panic: Option<crate::RuntimeShutdownSignalPanic>,
}

pub(crate) enum InterruptionTime {
    BeforeStop {
        sampled_at: Option<tokio::time::Instant>,
    },
    DuringStop,
}

impl ShutdownState {
    fn interruption_time(
        &self,
        sample: impl FnOnce() -> Option<tokio::time::Instant>,
    ) -> InterruptionTime {
        match self.request {
            Some(_) => InterruptionTime::DuringStop,
            None => InterruptionTime::BeforeStop {
                sampled_at: sample(),
            },
        }
    }

    fn record_request(&mut self, candidate: ShutdownRequest) -> tokio::time::Instant {
        match &mut self.request {
            Some(request) => {
                request.observed_at = request.observed_at.earliest(candidate.observed_at);
                // Existing allowance_started_at is already bounded by an earlier stop;
                // only tighten by the candidate's acknowledged bound, not captured_at.
                request.allowance_started_at = request
                    .allowance_started_at
                    .min(candidate.observed_at.acknowledged());
                if let EnclosingClock::Since(parent_started) = candidate.enclosing {
                    request.enclosing = match request.enclosing {
                        EnclosingClock::Absent => EnclosingClock::Since(parent_started),
                        EnclosingClock::Since(current) => {
                            EnclosingClock::Since(current.min(parent_started))
                        }
                    };
                }
                request.observed_at.acknowledged()
            }
            None => self.request.insert(candidate).observed_at.acknowledged(),
        }
    }
}

// Shared with unclassified reports without keeping the shutdown watch channel open.
pub(crate) struct EnclosingStopClock(Arc<Mutex<ShutdownState>>);

impl EnclosingStopClock {
    pub(crate) fn started_at(&self) -> Option<tokio::time::Instant> {
        match self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .request
            .as_ref()?
            .enclosing
        {
            EnclosingClock::Absent => None,
            EnclosingClock::Since(started) => Some(started),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ShutdownHandle {
    signal: ShutdownSignal,
}

impl ShutdownSignal {
    #[cfg(test)]
    pub(crate) fn channel() -> (Self, watch::Receiver<bool>) {
        Self::channel_on(CapturedClock::current().expect("test runtime"))
    }

    pub(crate) fn channel_on(clock: CapturedClock) -> (Self, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        (
            Self {
                clock,
                shutdown_tx,
                startup: None,
                state: Arc::new(Mutex::new(ShutdownState::default())),
            },
            shutdown_rx,
        )
    }

    // If even a fresh sampling thread is unavailable during TLS teardown, start
    // allowances conservatively in the owner's time domain. Never extend them.
    fn now_or_lower_bound(&self) -> tokio::time::Instant {
        self.clock.sample().unwrap_or(self.clock.captured_at)
    }

    pub(crate) fn track_startup(&mut self, startup: crate::startup::Initialization) {
        self.startup = Some(startup);
    }

    pub(crate) fn handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            signal: self.clone(),
        }
    }

    pub(crate) fn request(&self) {
        self.request_with(crate::RuntimeShutdownCause::Requested);
    }

    pub(crate) fn request_after_signal_trigger(
        &self,
        task_state: &crate::shutdown_signal::ShutdownSignalTaskState,
        trigger: crate::shutdown_signal::SignalTrigger,
    ) {
        use crate::shutdown_signal::SignalTrigger;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let cause = match trigger {
            SignalTrigger::Output(None) => crate::RuntimeShutdownCause::Requested,
            SignalTrigger::Output(Some(error)) => {
                debug_assert!(
                    state.signal_error.is_none(),
                    "one signal produces one output"
                );
                state.signal_error.get_or_insert(error);
                crate::RuntimeShutdownCause::SignalFailed
            }
            SignalTrigger::PollPanicked { id, message } => {
                state.signal_panic = Some(crate::RuntimeShutdownSignalPanic::Poll { message });
                crate::RuntimeShutdownCause::DescendantFailure {
                    task: crate::shutdown_signal::TASK_NAME,
                    id,
                }
            }
        };
        if state.request.is_none() {
            task_state.mark_initiating();
            state.record_request(ShutdownRequest::native(
                self.clock.sample(),
                self.clock.captured_at,
                cause,
            ));
        }
        drop(state);
        self.publish_request();
    }

    pub(crate) fn signal_error(&self) -> Option<crate::RuntimeShutdownSignalError> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .signal_error
            .clone()
    }

    pub(crate) fn signal_destruction_panicked(&self, message: String) {
        use crate::RuntimeShutdownSignalPanic;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.signal_panic = Some(match state.signal_panic.take() {
            Some(RuntimeShutdownSignalPanic::Poll {
                message: poll_message,
            }) => RuntimeShutdownSignalPanic::PollAndDestruction {
                poll_message,
                destruction_message: message,
            },
            None => RuntimeShutdownSignalPanic::Destruction { message },
            Some(observed) => observed,
        });
    }

    pub(crate) fn signal_panic(&self) -> Option<crate::RuntimeShutdownSignalPanic> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signal_panic
            .clone()
    }

    pub(crate) fn request_with(&self, cause: crate::RuntimeShutdownCause) {
        self.request_with_sample(cause, || self.clock.sample());
    }

    pub(crate) fn request_with_sample(
        &self,
        cause: crate::RuntimeShutdownCause,
        sample: impl FnOnce() -> Option<tokio::time::Instant>,
    ) {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.request.is_none() {
                state.record_request(ShutdownRequest::native(
                    sample(),
                    self.clock.captured_at,
                    cause,
                ));
            }
        }
        self.publish_request();
    }

    fn publish_request(&self) {
        if let Some(startup) = &self.startup {
            startup.stop();
        }
        self.shutdown_tx.send_replace(true);
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .request
            .is_some()
    }

    // Sample under the request lock to serialize ordering against native stop requests.
    pub(crate) fn interruption_time(&self) -> InterruptionTime {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.interruption_time(|| self.clock.sample())
    }

    #[cfg(test)]
    pub(crate) fn requested_at(&self) -> Option<tokio::time::Instant> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .request
            .as_ref()
            .and_then(|request| request.observed_at.sampled())
    }

    pub(crate) fn allowance_started_at(&self) -> Option<tokio::time::Instant> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .request
            .as_ref()
            .map(|request| request.allowance_started_at)
    }

    pub(crate) fn enclosing_clock(&self) -> EnclosingStopClock {
        EnclosingStopClock(self.state.clone())
    }

    pub(crate) fn request_enclosing_since(
        &self,
        started: tokio::time::Instant,
    ) -> tokio::time::Instant {
        self.request_enclosing_with_sample(started, || self.clock.sample())
    }

    fn request_enclosing_with_sample(
        &self,
        started: tokio::time::Instant,
        sample: impl FnOnce() -> Option<tokio::time::Instant>,
    ) -> tokio::time::Instant {
        let earliest = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.record_request(ShutdownRequest::enclosing(
                started,
                sample(),
                self.clock.captured_at,
            ))
        };
        self.publish_request();
        earliest
    }

    pub(crate) fn cause(&self) -> crate::RuntimeShutdownCause {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .request
            .as_ref()
            .map_or(crate::RuntimeShutdownCause::Requested, |request| {
                request.cause.clone()
            })
    }

    // Read the clock after subscribing, and keep listening after the first stop.
    // An enclosing owner can tighten a deadline while settlement is already waiting.
    pub(crate) async fn phase_elapsed(&self, allowance: Duration) {
        let mut updates = self.shutdown_tx.subscribe();
        loop {
            updates.borrow_and_update();
            let started = self
                .allowance_started_at()
                .expect("phase wait follows a stop request");
            let deadline = started
                .checked_add(allowance)
                .unwrap_or_else(|| self.now_or_lower_bound());
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => return,
                _ = updates.changed() => {},
            }
        }
    }

    pub(crate) async fn requested(&self) {
        wait_for_request(&mut self.shutdown_tx.subscribe()).await;
    }
}

impl ShutdownHandle {
    pub(crate) fn request(&self) {
        self.signal.request();
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.signal.is_requested()
    }

    pub(crate) fn request_since(&self, started: tokio::time::Instant) -> tokio::time::Instant {
        self.signal.request_enclosing_since(started)
    }

    pub(crate) async fn requested(&self) {
        self.signal.requested().await;
    }
}

pub(crate) fn is_requested_or_closed(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

pub(crate) async fn wait_for_request(shutdown: &mut watch::Receiver<bool>) {
    while !is_requested_or_closed(shutdown) {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) async fn wait_for_request_or_timeout(
    shutdown: &mut watch::Receiver<bool>,
    timeout: Duration,
) -> bool {
    tokio::select! {
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
        _ = sleep(timeout) => false,
    }
}

#[cfg(test)]
mod tests;
