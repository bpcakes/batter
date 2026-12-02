use super::{ClockSample, Readiness, Shared};
use tokio::time::Instant;

/// First-readiness evidence, retained independently of later drain/stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadinessProgress {
    Pending(Option<Instant>),
    Ready,
    Stopped,
    DeadlineExceeded,
}

impl ReadinessProgress {
    pub(super) fn may_become_ready(self, now: impl FnOnce() -> ClockSample) -> bool {
        matches!(self, Self::Pending(deadline) if deadline.is_none_or(|end| now().before(end)))
    }

    pub(super) fn stop(&mut self, now: impl FnOnce() -> ClockSample) {
        if let Self::Pending(deadline) = *self {
            *self = if deadline.is_some_and(|end| now().lower_bound() >= end) {
                Self::DeadlineExceeded
            } else {
                Self::Stopped
            };
        }
    }
}

impl Shared {
    pub(crate) fn set_readiness_deadline(&self, deadline: Instant) {
        let clock_changed = {
            let mut state = self.lock();
            let changed = state.bind_driver_timer();
            if matches!(state.progress, ReadinessProgress::Pending(_)) {
                state.progress = ReadinessProgress::Pending(Some(deadline));
            }
            changed
        };
        if clock_changed {
            self.changed.notify_waiters();
        }
        self.expire_readiness();
    }

    pub(crate) fn expire_readiness(&self) {
        {
            let mut state = self.lock();
            let ReadinessProgress::Pending(Some(end)) = state.progress else {
                return;
            };
            let now = state.driver.sample();
            if now.lower_bound() < end {
                return;
            }
            state.progress = ReadinessProgress::DeadlineExceeded;
            state.request_drain_at(now, None);
            self.publish_readiness(&state);
        }
        self.drain.cancel();
        self.changed.notify_waiters();
    }

    pub(crate) fn startup_progress(&self) -> ReadinessProgress {
        self.lock().progress
    }

    pub(crate) async fn wait_startup(&self) -> ReadinessProgress {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let progress = self.startup_progress();
            if !matches!(progress, ReadinessProgress::Pending(_)) {
                return progress;
            }
            // An abandoned supervisor publishes Draining before notification.
            if matches!(self.readiness(), Readiness::Draining | Readiness::Stopped) {
                return ReadinessProgress::Stopped;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::state::Supervision;
    use std::time::Duration;

    #[test]
    fn only_a_current_sample_can_grant_deadline_gated_readiness() {
        let at = Instant::now();
        let future = ReadinessProgress::Pending(Some(at + Duration::from_secs(1)));
        assert!(future.may_become_ready(|| ClockSample::Current(at)));
        assert!(!future.may_become_ready(|| ClockSample::LowerBound(at)));
        assert!(ReadinessProgress::Pending(None).may_become_ready(|| ClockSample::LowerBound(at)));
        let mut expired = ReadinessProgress::Pending(Some(at));
        expired.stop(|| ClockSample::LowerBound(at));
        assert_eq!(expired, ReadinessProgress::DeadlineExceeded);
    }

    #[test]
    fn only_a_pending_deadline_requests_a_clock_read() {
        for mut progress in [
            ReadinessProgress::Ready,
            ReadinessProgress::Stopped,
            ReadinessProgress::DeadlineExceeded,
            ReadinessProgress::Pending(None),
        ] {
            let _eligible = progress.may_become_ready(|| panic!("read clock without a deadline"));
            progress.stop(|| panic!("sampled a decided stop"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transition_refuses_late_readiness_before_timer_poll() {
        let shared = Shared::new(Supervision::Driven(Duration::from_secs(1)));
        shared.set_readiness_deadline(Instant::now() + Duration::from_secs(1));
        shared.start_driver();
        tokio::time::advance(Duration::from_secs(1)).await;
        shared.mark_ready();
        assert_eq!(shared.readiness(), Readiness::Starting);
        shared.expire_readiness();
        assert_eq!(shared.readiness(), Readiness::Draining);
        assert_eq!(
            shared.startup_progress(),
            ReadinessProgress::DeadlineExceeded
        );
    }
}
