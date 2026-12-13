use thiserror::Error;

use crate::{Capacity, CounterKey, FixedWindowPolicy, PolicySubject, RateLimitPolicy, SubjectKey};

/// A proposed quota charge (cost 1 by default) against a policy and opaque subject,
/// validated to be nonzero and within the policy capacity.
#[derive(Debug, Eq, PartialEq)]
pub struct Check<'a, P: RateLimitPolicy + ?Sized = FixedWindowPolicy> {
    policy: &'a P,
    subject: SubjectKey,
    cost: u64,
}

impl<P: RateLimitPolicy + ?Sized> Copy for Check<'_, P> {}

impl<P: RateLimitPolicy + ?Sized> Clone for Check<'_, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, P: RateLimitPolicy + ?Sized> Check<'a, P> {
    /// Constructs a cost-1 check bound to the policy carried by `subject` (a
    /// [`PolicySubject`]).
    pub const fn new(subject: PolicySubject<'a, P>) -> Self {
        let (policy, subject) = subject.into_parts();
        Self {
            policy,
            subject,
            cost: 1,
        }
    }

    /// Returns this check with `cost`, failing if `cost` is zero or exceeds policy capacity.
    ///
    /// # Errors
    ///
    /// Returns an error if `cost` is zero or exceeds policy capacity.
    pub fn with_cost(mut self, cost: u64) -> Result<Self, CheckError> {
        validate_cost(self.policy, cost)?;
        self.cost = cost;
        Ok(self)
    }

    /// Returns the policy evaluated by this check.
    pub const fn policy(&self) -> &'a P {
        self.policy
    }

    /// Returns an unbound copy of the opaque subject key for backend/adapter integration
    /// (escapes [`Check::new`]'s policy binding if bound elsewhere).
    pub const fn subject(&self) -> SubjectKey {
        self.subject
    }

    /// Returns the complete logical identity of the stored counter.
    pub fn counter_key(&self) -> CounterKey {
        CounterKey::new(self.policy.fingerprint(), self.subject)
    }

    /// Returns the nonzero quota cost.
    pub const fn cost(&self) -> u64 {
        self.cost
    }

    /// Returns the cost as an exact `i64` (valid because policy capacity is at most
    /// [`MAX_LIMIT`](crate::MAX_LIMIT), i.e., `i64::MAX`).
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use runlimit_core::{Check, FixedWindowPolicy, PolicyId, ScopeId, SubjectKey};
    /// let policy = FixedWindowPolicy::new(
    ///     PolicyId::new("api.submit").unwrap(),
    ///     ScopeId::new("owner").unwrap(),
    ///     10,
    ///     Duration::from_secs(60),
    /// )
    /// .unwrap();
    /// let check = Check::new(SubjectKey::from_digest([1; 32]).bind(&policy))
    ///     .with_cost(3)
    ///     .unwrap();
    /// assert_eq!(check.cost_i64(), 3);
    /// ```
    pub const fn cost_i64(&self) -> i64 {
        // Validated against the policy capacity in `with_cost`.
        self.cost.cast_signed()
    }
}

fn validate_cost<P: RateLimitPolicy + ?Sized>(policy: &P, cost: u64) -> Result<(), CheckError> {
    if cost == 0 {
        return Err(CheckError::ZeroCost);
    }
    let capacity = policy.capacity();
    if cost > capacity.get() {
        return Err(CheckError::CostExceedsCapacity { cost, capacity });
    }
    Ok(())
}

/// An invalid check cost.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CheckError {
    /// The requested cost was zero.
    #[error("check cost must be greater than zero")]
    ZeroCost,
    /// The requested cost exceeded the referenced policy's capacity.
    #[error("check cost ({cost}) exceeds the policy capacity ({capacity})")]
    CostExceedsCapacity {
        /// Requested cost.
        cost: u64,
        /// Maximum cost accepted by the policy.
        capacity: Capacity,
    },
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Check, CheckError};
    use crate::{Capacity, FixedWindowPolicy, PolicyId, ScopeId, SubjectKey};

    fn policy() -> FixedWindowPolicy {
        FixedWindowPolicy::new(
            PolicyId::new("auth.login").unwrap(),
            ScopeId::new("client").unwrap(),
            8,
            Duration::from_mins(1),
        )
        .unwrap()
    }

    #[test]
    fn defaults_to_one_unit_of_cost() {
        let policy = policy();
        let subject = SubjectKey::from_digest([1; 32]);
        let check = Check::new(subject.bind(&policy));

        assert_eq!(check.policy(), &policy);
        assert_eq!(check.subject(), subject);
        assert_eq!(check.cost(), 1);
    }

    #[test]
    fn accepts_cost_up_to_and_including_the_limit() {
        let policy = policy();
        let subject = SubjectKey::from_digest([2; 32]);

        assert_eq!(
            Check::new(subject.bind(&policy))
                .with_cost(3)
                .unwrap()
                .cost(),
            3
        );
        assert_eq!(
            Check::new(subject.bind(&policy))
                .with_cost(policy.limit().get())
                .unwrap()
                .cost(),
            policy.limit().get()
        );
    }

    #[test]
    fn rejects_zero_cost() {
        let policy = policy();

        assert_eq!(
            Check::new(SubjectKey::from_digest([3; 32]).bind(&policy)).with_cost(0),
            Err(CheckError::ZeroCost)
        );
    }

    #[test]
    fn rejects_cost_above_policy_limit() {
        let policy = policy();

        assert_eq!(
            Check::new(SubjectKey::from_digest([4; 32]).bind(&policy)).with_cost(9),
            Err(CheckError::CostExceedsCapacity {
                cost: 9,
                capacity: Capacity::new(8).unwrap(),
            })
        );
    }
}
