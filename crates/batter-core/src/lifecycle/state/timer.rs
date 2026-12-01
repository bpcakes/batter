use tokio::{
    runtime::{Handle, RuntimeFlavor},
    time::Instant,
};

/// A lower bound can shorten an allowance or establish expiry. Only a current
/// sample can prove that a deadline is still in the future.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ClockSample {
    Current(Instant),
    LowerBound(Instant),
}

impl ClockSample {
    pub(super) const fn lower_bound(self) -> Instant {
        match self {
            Self::Current(at) | Self::LowerBound(at) => at,
        }
    }

    pub(super) fn earliest(self, other: Self) -> Self {
        match (self, other) {
            (Self::Current(a), Self::Current(b)) => Self::Current(a.min(b)),
            (Self::LowerBound(a), Self::LowerBound(b)) => Self::LowerBound(a.min(b)),
            (Self::LowerBound(bound), Self::Current(at))
            | (Self::Current(at), Self::LowerBound(bound)) => {
                if at < bound {
                    Self::Current(at)
                } else {
                    Self::LowerBound(bound)
                }
            }
        }
    }

    pub(super) fn before(self, deadline: Instant) -> bool {
        matches!(self, Self::Current(at) if at < deadline)
    }
}

/// Multithread Tokio runtimes and off-runtime requests use the system clock.
#[derive(Clone)]
pub(super) enum DriverClock {
    System,
    Adjustable { handle: Handle, captured: Instant },
}

impl DriverClock {
    pub(super) fn capture() -> Self {
        match Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::CurrentThread => {
                Self::Adjustable {
                    handle,
                    captured: Instant::now(),
                }
            }
            _ => Self::System,
        }
    }

    pub(super) fn shares_domain(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::System, Self::System) => true,
            (Self::Adjustable { handle: a, .. }, Self::Adjustable { handle: b, .. }) => {
                a.id() == b.id()
            }
            _ => false,
        }
    }

    pub(super) fn sample(&self) -> ClockSample {
        let Self::Adjustable { handle, captured } = self else {
            return ClockSample::Current(std::time::Instant::now().into());
        };
        if Handle::try_current().is_ok_and(|caller| caller.id() == handle.id()) {
            return ClockSample::Current(Instant::now());
        }
        // The foreign caller's Tokio TLS may already be borrowed or destroyed.
        let runtime = handle.clone();
        let sample = std::thread::Builder::new()
            .spawn(move || {
                let _entered = runtime.enter();
                Instant::now()
            })
            .ok()
            .and_then(|thread| thread.join().ok());
        sample.map_or(ClockSample::LowerBound(*captured), ClockSample::Current)
    }
}

/// Before ownership, only a stop request establishes a timer. Owned launch fixes
/// the timer, while first poll independently enables readiness.
pub(super) enum DriverState {
    Unbound,
    PrelaunchStop(DriverClock),
    Owned(DriverClock),
    Running(DriverClock),
}

impl DriverState {
    pub(super) fn clock(&self) -> Option<&DriverClock> {
        match self {
            Self::Unbound => None,
            Self::PrelaunchStop(timer) | Self::Owned(timer) | Self::Running(timer) => Some(timer),
        }
    }

    pub(super) fn sample(&self) -> ClockSample {
        self.clock()
            .map_or_else(|| DriverClock::capture().sample(), DriverClock::sample)
    }

    pub(super) fn running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}
