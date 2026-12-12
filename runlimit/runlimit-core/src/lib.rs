//! Framework-neutral contracts shared by Runlimit storage backends.
//!
//! This crate defines anchored fixed-window and GCRA policies, opaque subject
//! keys, checks, and backend-independent decisions. Its own code uses no async
//! runtime, transport framework, or persistence integration, although its
//! `batter-core` dependency brings Tokio into the build.
//!
//! Applications own subject normalization and policy selection. Raw subjects
//! should be converted to policy-bound [`PolicySubject`] values with
//! [`KeyHasher`] before they cross into a storage backend.
//! Async application adapters can use [`Limiter`] for generic dispatch across
//! storage backends without requiring boxed futures.
//!
//! The optional `serde` feature provides validated policy and response-metadata
//! wire types. Opaque [`SubjectKey`], [`CounterKey`], and
//! [`PolicyFingerprint`] values intentionally remain non-serializable.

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
