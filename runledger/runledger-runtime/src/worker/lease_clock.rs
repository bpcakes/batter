use tokio::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) struct LeaseClock {
    ttl: Duration,
    // Monotonic bracket [floor_at, ceiling_at] around PostgreSQL's last confirmed
    // claim/renewal timestamp: floor_at + ttl <= lease_expires_at <= ceiling_at + ttl.
    floor_at: Instant,
    ceiling_at: Instant,
}

impl LeaseClock {
    pub(super) fn new(lease_ttl_seconds: i32, floor_at: Instant, ceiling_at: Instant) -> Self {
        Self {
            ttl: Duration::from_secs(lease_ttl_seconds.max(1) as u64),
            floor_at,
            ceiling_at: ceiling_at.max(floor_at),
        }
    }

    pub(super) fn record_renewal(&mut self, attempt_started_at: Instant, confirmed_at: Instant) {
        self.floor_at = attempt_started_at;
        self.ceiling_at = confirmed_at.max(attempt_started_at);
    }

    pub(super) fn record_unobserved_renewal_upper_bound(&mut self, dropped_at: Instant) {
        self.ceiling_at = self.ceiling_at.max(dropped_at);
    }

    pub(super) fn next_heartbeat_at(self, budget: Duration) -> Instant {
        self.floor_at + budget
    }

    pub(super) fn needs_pre_execution_refresh(self, now: Instant, budget: Duration) -> bool {
        now.saturating_duration_since(self.floor_at) >= budget
    }

    pub(super) fn safe_abort_deadline(self, budget: Duration) -> Instant {
        self.floor_at + self.ttl.saturating_sub(budget)
    }

    pub(super) fn heartbeat_deadline(self, now: Instant, budget: Duration) -> Instant {
        (now + budget).min(self.safe_abort_deadline(budget))
    }

    pub(super) fn pre_execution_renewal_deadline(self, now: Instant, budget: Duration) -> Instant {
        (now + budget).min(self.completion_lease_end())
    }

    pub(super) fn completion_lease_end(self) -> Instant {
        self.ceiling_at + self.ttl
    }
}

pub(super) fn heartbeat_maintenance_budget(lease_ttl_seconds: i32) -> Duration {
    // Use millisecond precision so directly constructed one- and two-second
    // configurations retain the same three-part lease budget as longer TTLs.
    let lease_ttl_millis = lease_ttl_seconds.max(1) as u64 * 1_000;
    Duration::from_millis((lease_ttl_millis / 3).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_budget_preserves_one_third_for_short_and_default_leases() {
        assert_eq!(heartbeat_maintenance_budget(1), Duration::from_millis(333));
        assert_eq!(heartbeat_maintenance_budget(2), Duration::from_millis(666));
        assert_eq!(heartbeat_maintenance_budget(60), Duration::from_secs(20));
    }

    #[test]
    fn lease_clock_caps_delayed_heartbeats_and_anchors_completion_to_last_renewal() {
        let claimed = Instant::now();
        let budget = heartbeat_maintenance_budget(6);
        let mut clock = LeaseClock::new(6, claimed, claimed + Duration::from_millis(50));
        assert_eq!(
            clock.next_heartbeat_at(budget),
            claimed + Duration::from_secs(2)
        );
        assert_eq!(
            clock.heartbeat_deadline(claimed + Duration::from_millis(3_200), budget),
            claimed + Duration::from_secs(4)
        );
        assert_eq!(
            clock.completion_lease_end(),
            claimed + Duration::from_millis(6_050)
        );

        let renewal_start = claimed + Duration::from_secs(3);
        let renewal_end = claimed + Duration::from_millis(3_100);
        clock.record_renewal(renewal_start, renewal_end);
        assert_eq!(
            clock.next_heartbeat_at(budget),
            renewal_start + Duration::from_secs(2)
        );
        assert_eq!(
            clock.completion_lease_end(),
            renewal_end + Duration::from_secs(6)
        );
    }

    #[test]
    fn lease_clock_supports_stale_claim_refresh_and_in_flight_heartbeat_ceiling() {
        let claim_started = Instant::now();
        let claim_finished = claim_started + Duration::from_secs(9);
        let budget = heartbeat_maintenance_budget(12);
        let clock = LeaseClock::new(12, claim_started, claim_finished);
        assert!(clock.needs_pre_execution_refresh(claim_finished, budget));
        assert_eq!(
            clock.pre_execution_renewal_deadline(claim_finished, budget),
            claim_finished + Duration::from_secs(4)
        );

        let budget_6s = heartbeat_maintenance_budget(6);
        let clock_6s = LeaseClock::new(6, claim_started, claim_started);
        assert!(
            !clock_6s.needs_pre_execution_refresh(
                claim_started + Duration::from_millis(1_999),
                budget_6s
            )
        );
        assert!(
            clock_6s.needs_pre_execution_refresh(claim_started + Duration::from_secs(2), budget_6s)
        );
        assert!(
            clock_6s.needs_pre_execution_refresh(
                claim_started + Duration::from_millis(3_950),
                budget_6s
            )
        );

        let mut in_flight = LeaseClock::new(6, claim_started, claim_started);
        let dropped_at = claim_started + Duration::from_secs(2);
        in_flight.record_unobserved_renewal_upper_bound(dropped_at);
        assert_eq!(
            in_flight.completion_lease_end(),
            dropped_at + Duration::from_secs(6)
        );
    }
}
