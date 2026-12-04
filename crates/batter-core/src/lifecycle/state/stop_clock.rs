use super::timer::{ClockSample, DriverClock};
use std::time::Duration;
use tokio::time::Instant;

/// Whether a stop-clock observation belongs to the initial clock or to a clock
/// domain rebound onto the owning driver at launch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DeadlineEpoch {
    #[default]
    Initial,
    Rebound,
}

/// Both drain and forced cancellation retain the same stop window. Tightening
/// that window never moves the instant at which cancellation actually began.
/// Forced cancellation retains its [`ClockSample`] so an uncertain lower bound
/// closes admission without publishing a fabricated cancellation timestamp.
#[derive(Clone, Copy, Default)]
pub(super) enum StopClock {
    #[default]
    NotStopping,
    Draining(StopWindow),
    Forced {
        window: StopWindow,
        cancelled: ClockSample,
    },
}

#[derive(Clone, Copy)]
pub(super) enum StopWindow {
    /// Drain preceded launch and the remaining allowance could not be established.
    PrelaunchBudgetLost(Instant),
    Recorded {
        started: ClockSample,
        latest_prior_interruption: Option<Instant>,
        epoch: DeadlineEpoch,
    },
}

impl StopWindow {
    fn new(started: ClockSample) -> Self {
        Self::Recorded {
            started,
            latest_prior_interruption: None,
            epoch: DeadlineEpoch::Initial,
        }
    }

    fn started(self) -> Instant {
        match self {
            Self::PrelaunchBudgetLost(bound) => bound,
            Self::Recorded { started, .. } => started.lower_bound(),
        }
    }

    pub(super) fn deadline(self, allowance: Duration) -> Option<Instant> {
        match self {
            Self::PrelaunchBudgetLost(bound) => Some(bound),
            Self::Recorded { started, .. } => started.lower_bound().checked_add(allowance),
        }
    }

    pub(super) fn epoch(self) -> DeadlineEpoch {
        match self {
            Self::PrelaunchBudgetLost(_) => DeadlineEpoch::Rebound,
            Self::Recorded { epoch, .. } => epoch,
        }
    }
}

impl StopClock {
    pub(super) fn window(self) -> Option<StopWindow> {
        match self {
            Self::NotStopping => None,
            Self::Draining(window) | Self::Forced { window, .. } => Some(window),
        }
    }

    pub(super) fn started(self) -> Option<Instant> {
        self.window().map(StopWindow::started)
    }

    pub(super) fn is_forced(self) -> bool {
        matches!(self, Self::Forced { .. })
    }

    pub(super) fn cancelled(self) -> Option<Instant> {
        match self {
            Self::Forced {
                cancelled: ClockSample::Current(at),
                ..
            } => Some(at),
            Self::NotStopping
            | Self::Draining(_)
            | Self::Forced {
                cancelled: ClockSample::LowerBound(_),
                ..
            } => None,
        }
    }

    pub(super) fn force(&mut self, now: ClockSample) {
        if !matches!(self, Self::Forced { .. }) {
            *self = Self::Forced {
                window: self.window().unwrap_or_else(|| StopWindow::new(now)),
                cancelled: now,
            };
        }
    }

    /// Returns whether a previously settled component's interruption now
    /// overlaps the tightened process stop window.
    pub(super) fn tighten(&mut self, candidate: ClockSample) -> bool {
        let window = match self {
            Self::NotStopping => {
                *self = Self::Draining(StopWindow::new(candidate));
                return false;
            }
            Self::Draining(window) | Self::Forced { window, .. } => window,
        };
        match window {
            StopWindow::PrelaunchBudgetLost(bound) => {
                *bound = (*bound).min(candidate.lower_bound());
                false
            }
            StopWindow::Recorded {
                started,
                latest_prior_interruption,
                ..
            } => {
                *started = started.earliest(candidate);
                latest_prior_interruption
                    .is_some_and(|interruption| interruption >= started.lower_bound())
            }
        }
    }

    pub(super) fn record_prior_interruption(&mut self, latest_at: Instant) -> bool {
        let window = match self {
            Self::NotStopping => {
                panic!("managed settlement prior interruption recorded before drain started")
            }
            Self::Draining(window) | Self::Forced { window, .. } => window,
        };
        match window {
            StopWindow::PrelaunchBudgetLost(_) => {
                panic!("managed work cannot start after a prelaunch drain")
            }
            StopWindow::Recorded {
                started,
                latest_prior_interruption,
                ..
            } => {
                let updated =
                    latest_prior_interruption.map_or(latest_at, |previous| previous.max(latest_at));
                *latest_prior_interruption = Some(updated);
                updated >= started.lower_bound()
            }
        }
    }

    /// No managed work has started before launch. Transfer the time already
    /// spent draining onto the new owner's timeline, sampling the owner first
    /// so time spent reading the old clock consumes the allowance.
    pub(super) fn rebind(&mut self, previous: &DriverClock, owner: &DriverClock) {
        let Some(window) = self.window() else { return };
        let now = owner.sample().lower_bound();
        let old = previous.sample();
        let translate = |at| match old {
            ClockSample::Current(old_now) => now.checked_sub(old_now.saturating_duration_since(at)),
            ClockSample::LowerBound(_) => None,
        };
        let window = match window {
            StopWindow::Recorded { started, .. } => translate(started.lower_bound())
                .map(|at| StopWindow::Recorded {
                    started: ClockSample::LowerBound(at),
                    latest_prior_interruption: None,
                    epoch: DeadlineEpoch::Rebound,
                })
                .unwrap_or(StopWindow::PrelaunchBudgetLost(now)),
            StopWindow::PrelaunchBudgetLost(_) => StopWindow::PrelaunchBudgetLost(now),
        };
        *self = match *self {
            Self::NotStopping => return,
            Self::Draining(_) => Self::Draining(window),
            Self::Forced { cancelled, .. } => {
                let rebound = match cancelled {
                    ClockSample::Current(at) => {
                        ClockSample::LowerBound(translate(at).unwrap_or(now))
                    }
                    ClockSample::LowerBound(_) => ClockSample::LowerBound(now),
                };
                Self::Forced {
                    window,
                    cancelled: rebound,
                }
            }
        };
    }
}
