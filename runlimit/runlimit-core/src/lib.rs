//! Runlimit contracts for fixed-window and GCRA policies, opaque keys, checks and decisions.
//! The [`Limiter`] trait lets adapters work across backends. The optional `serde` feature
//! excludes opaque keys and policy fingerprints.

pub mod attempts;
mod batch;
mod check;
mod counter;
mod decision;
mod diagnostic;
pub mod gcra;
mod identifier;
mod key;
mod limiter;
mod observation;
mod observer_panic;
mod policy;

pub use batch::{BatchError, validate_batch};
pub use check::{Check, CheckError};
pub use counter::CounterKey;
pub use decision::{
    Admitted, AdmittedView, Allowance, AvailableExceedsCapacity, BatchDecision, BatchDecisionView,
    Decision, DecisionView, Delay, Denial, DeniedIndexOutOfRange, EmptyAllowedBatch, QuotaDenial,
    UsageExceedsCapacity,
};
pub use identifier::{IdentifierError, MAX_IDENTIFIER_LENGTH, PolicyId, ScopeId};
pub use key::{KeyHasher, KeyHasherError, PolicySubject, SubjectKey};
pub use limiter::Limiter;
pub use observation::{
    AdmissionObservation, AdmissionOperation, AdmissionOutcome, AdmissionPolicy,
    CapacityObservation, CleanupObservation, CleanupOutcome, ConsumptionStatus, Observation,
    Observer, observe_safely,
};
pub use policy::{
    Capacity, CapacityError, FixedWindowPolicy, GcraPolicy, GcraPolicyError, MAX_LIMIT, MAX_WINDOW,
    MAX_WINDOW_MILLIS, PolicyError, PolicyFingerprint, QuotaMode, QuotaPeriod, QuotaPeriodError,
    RateLimitPolicy,
};
