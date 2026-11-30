//! How policy backoff and a handler's retry hint resolve to one schedule.

use chrono::{DateTime, Utc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::jobs::queue) enum RetryTimingSource {
    Policy,
    HandlerNotBefore,
}

impl RetryTimingSource {
    pub(super) const fn as_db_value(self) -> &'static str {
        match self {
            Self::Policy => "POLICY",
            Self::HandlerNotBefore => "HANDLER_NOT_BEFORE",
        }
    }
}

/// The durable outcome of reconciling policy backoff with an optional handler
/// lower bound. The variants deliberately encode the audit relationship:
/// policy-only retries have no handler timestamp, policy-won retries retain a
/// superseded handler timestamp, and handler-won retries use that timestamp as
/// their effective schedule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::jobs::queue) enum ResolvedRetryTiming {
    PolicyOnly {
        policy_retry_delay_ms: i32,
        effective_next_run_at: DateTime<Utc>,
    },
    PolicyWonOverHandlerHint {
        policy_retry_delay_ms: i32,
        requested_retry_not_before: DateTime<Utc>,
        effective_next_run_at: DateTime<Utc>,
    },
    HandlerHintWon {
        policy_retry_delay_ms: i32,
        requested_retry_not_before: DateTime<Utc>,
    },
}

impl ResolvedRetryTiming {
    pub(in crate::jobs::queue) const fn policy_retry_delay_ms(self) -> i32 {
        match self {
            Self::PolicyOnly {
                policy_retry_delay_ms,
                ..
            }
            | Self::PolicyWonOverHandlerHint {
                policy_retry_delay_ms,
                ..
            }
            | Self::HandlerHintWon {
                policy_retry_delay_ms,
                ..
            } => policy_retry_delay_ms,
        }
    }

    pub(in crate::jobs::queue) const fn requested_retry_not_before(self) -> Option<DateTime<Utc>> {
        match self {
            Self::PolicyOnly { .. } => None,
            Self::PolicyWonOverHandlerHint {
                requested_retry_not_before,
                ..
            }
            | Self::HandlerHintWon {
                requested_retry_not_before,
                ..
            } => Some(requested_retry_not_before),
        }
    }

    pub(in crate::jobs::queue) const fn effective_next_run_at(self) -> DateTime<Utc> {
        match self {
            Self::PolicyOnly {
                effective_next_run_at,
                ..
            }
            | Self::PolicyWonOverHandlerHint {
                effective_next_run_at,
                ..
            } => effective_next_run_at,
            Self::HandlerHintWon {
                requested_retry_not_before,
                ..
            } => requested_retry_not_before,
        }
    }

    pub(in crate::jobs::queue) const fn source(self) -> RetryTimingSource {
        match self {
            Self::PolicyOnly { .. } | Self::PolicyWonOverHandlerHint { .. } => {
                RetryTimingSource::Policy
            }
            Self::HandlerHintWon { .. } => RetryTimingSource::HandlerNotBefore,
        }
    }

    pub(in crate::jobs::queue) const fn handler_hint_won_not_before(self) -> Option<DateTime<Utc>> {
        match self {
            Self::HandlerHintWon {
                requested_retry_not_before,
                ..
            } => Some(requested_retry_not_before),
            Self::PolicyOnly { .. } | Self::PolicyWonOverHandlerHint { .. } => None,
        }
    }
}
