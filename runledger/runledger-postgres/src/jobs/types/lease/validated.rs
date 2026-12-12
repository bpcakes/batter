use std::fmt;

use chrono::{DateTime, Utc};

/// Validated non-blank lease-owner identifier on a [`super::JobLeaseState::Leased`] row.
///
/// The inner string is private so callers cannot construct an empty or
/// whitespace-only owner and bypass the non-blank invariant documented on
/// [`super::JobLeaseState::owner`].
///
/// On upgrade, stop callers that write whitespace-only worker IDs and let
/// older reapers drain their leases before enabling strict readers. Verify
/// every leased row has a nonblank owner. The PostgreSQL rollout gate and
/// expired-owner repair are exercised in `tests/job_lease_isolation.rs`.
/// The repair relabels the matching queue row and unfinished attempt while
/// preserving the expired lease deadline.
///
/// ```compile_fail,E0423
/// use runledger_postgres::jobs::JobLeaseOwner;
///
/// let _ = JobLeaseOwner("".to_owned());
/// ```
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct JobLeaseOwner(String);

impl JobLeaseOwner {
    /// Constructs a validated non-blank lease owner.
    ///
    /// Returns `None` when `value.trim().is_empty()`.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        if value.trim().is_empty() {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Borrows the validated non-blank worker identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this owner and returns its underlying `String`.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for JobLeaseOwner {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for JobLeaseOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<str> for JobLeaseOwner {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for JobLeaseOwner {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for JobLeaseOwner {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<JobLeaseOwner> for str {
    fn eq(&self, other: &JobLeaseOwner) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<JobLeaseOwner> for &str {
    fn eq(&self, other: &JobLeaseOwner) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<JobLeaseOwner> for String {
    fn eq(&self, other: &JobLeaseOwner) -> bool {
        self.as_str() == other.as_str()
    }
}

impl From<JobLeaseOwner> for String {
    fn from(owner: JobLeaseOwner) -> Self {
        owner.into_inner()
    }
}

/// Validated positive 1-based attempt number (`>= 1`) recorded on leased,
/// retried, or completed job rows.
///
/// The inner `i32` is private so callers cannot construct a zero or negative
/// attempt on [`super::JobLeaseState::Leased`], [`super::JobLeaseState::Succeeded`],
/// or [`super::JobLeaseState::DeadLettered`].
///
/// ```compile_fail,E0423
/// use runledger_postgres::jobs::JobAttemptNumber;
///
/// let _ = JobAttemptNumber(0);
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct JobAttemptNumber(i32);

impl JobAttemptNumber {
    /// Constructs a validated positive 1-based attempt number.
    ///
    /// Returns `None` unless `attempt > 0`.
    #[must_use]
    pub const fn new(attempt: i32) -> Option<Self> {
        if attempt > 0 {
            Some(Self(attempt))
        } else {
            None
        }
    }

    /// Returns the validated positive 1-based `i32` attempt count.
    #[must_use]
    pub const fn get(self) -> i32 {
        self.0
    }
}

impl fmt::Display for JobAttemptNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<JobAttemptNumber> for i32 {
    fn from(attempt: JobAttemptNumber) -> Self {
        attempt.get()
    }
}

/// Positive attempt count and first-claim timestamp retained on a `PENDING` or
/// `CANCELED` job run after at least one attempt has been claimed.
///
/// An unattempted run (`attempt == 0`) has no `started_at` timestamp and
/// therefore carries `None` rather than a `JobPriorAttempt`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobPriorAttempt {
    attempt: JobAttemptNumber,
    started_at: DateTime<Utc>,
}

impl JobPriorAttempt {
    /// Constructs a validated prior-attempt summary.
    ///
    /// Returns `None` unless `attempt > 0`.
    #[must_use]
    pub const fn new(attempt: i32, started_at: DateTime<Utc>) -> Option<Self> {
        match JobAttemptNumber::new(attempt) {
            Some(attempt) => Some(Self {
                attempt,
                started_at,
            }),
            None => None,
        }
    }

    /// Positive 1-based attempt count recorded on this run before it returned
    /// to `PENDING` or became `CANCELED`.
    #[must_use]
    pub const fn attempt(self) -> i32 {
        self.attempt.get()
    }

    /// Validated positive attempt number recorded on this run.
    #[must_use]
    pub const fn attempt_number(self) -> JobAttemptNumber {
        self.attempt
    }

    /// Timestamp of the first claim in this run.
    #[must_use]
    pub const fn started_at(self) -> DateTime<Utc> {
        self.started_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_lease_owner_rejects_empty_and_whitespace_values() {
        for invalid in ["", " ", "   ", "\t", "\n\r", "\u{00A0}"] {
            assert_eq!(JobLeaseOwner::new(invalid), None, "must reject {invalid:?}");
        }
        let owner = JobLeaseOwner::new("worker-1").expect("valid owner");
        assert_eq!(owner.as_str(), "worker-1");
        assert_eq!(owner, "worker-1");
        assert_eq!(owner.to_string(), "worker-1");
        assert_eq!(owner.into_inner(), "worker-1");
    }

    #[test]
    fn job_attempt_number_and_prior_attempt_reject_non_positive_values() {
        let now = Utc::now();
        for invalid in [i32::MIN, -1, 0] {
            assert_eq!(JobAttemptNumber::new(invalid), None);
            assert_eq!(JobPriorAttempt::new(invalid, now), None);
        }
        let attempt = JobAttemptNumber::new(1).expect("positive attempt");
        assert_eq!(attempt.get(), 1);
        assert_eq!(i32::from(attempt), 1);
        assert_eq!(attempt.to_string(), "1");

        let prior = JobPriorAttempt::new(2, now).expect("positive prior attempt");
        assert_eq!(prior.attempt(), 2);
        assert_eq!(
            prior.attempt_number(),
            JobAttemptNumber::new(2).expect("positive attempt")
        );
        assert_eq!(prior.started_at(), now);
    }
}
