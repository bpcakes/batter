//! Native Runlimit admission under Batter operation deadlines (Unix only).
//! [`Quota::run`] performs one atomic quota check before work with no replay or refund.
//! `maintenance::register_in` constructs supervised PostgreSQL limiters with expiry cleanup.
//!
//! ```
//! # #[cfg(feature = "memory")]
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use batter_core::operation::OperationContext;
//! use batter_runlimit::{Checks, Quota, RunResult};
//! use runlimit_core::{Check, FixedWindowPolicy, KeyHasher, PolicyId, ScopeId};
//! use runlimit_memory::{MemoryStore, MemoryStoreConfig};
//! use std::{convert::Infallible, time::Duration};
//! let policy = FixedWindowPolicy::new(PolicyId::new("api.read")?, ScopeId::new("owner")?, 5, Duration::from_secs(60))?;
//! let hasher = KeyHasher::new([7; 32])?; // Test key; production loads its own secret.
//! let checks = [Check::new(hasher.hash_for(&policy, "owner-a"))];
//! let quota = Quota::new(MemoryStore::new(MemoryStoreConfig::new(100)?));
//! let context = batter_core::operation::OperationOwner::new(Duration::from_secs(1))?.into_context();
//! let result = quota.run(&context, Checks::new(&checks)?, |_| async {
//!     Ok::<_, Infallible>(42)
//! }).await;
//! assert!(matches!(result, RunResult::Admitted { work: Ok(42), .. }));
//! # Ok(()) }
//! ```
#![forbid(unsafe_code)]

/// Outcome-aware PostgreSQL attempts under one operation and transaction owner.
#[cfg(feature = "postgres")]
pub mod attempts;
#[cfg(feature = "postgres")]
pub mod grants;
#[cfg(feature = "postgres")]
pub mod maintenance;
pub mod quota;

/// The exact native policy and decision types used by this adapter.
pub use runlimit_core as native;

pub use quota::{
    Admission, AllowedBatch, Checks, ConsumptionError, EmptyChecks, InterruptedCheck, Quota,
    RunResult,
};
/// Re-exported native PostgreSQL backend (`postgres` feature).
/// Low-level unmaintained form; prefer [`maintenance::register_in`] for supervised services.
#[cfg(feature = "postgres")]
pub use runlimit_postgres as postgres;

/// Re-exported native process-local backend (`memory` feature), checked through [`Quota`].
///
/// ```
/// use batter_runlimit::memory::{MemoryStore, MemoryStoreConfig};
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let store: MemoryStore = MemoryStore::new(MemoryStoreConfig::new(64)?);
/// let _quota = batter_runlimit::Quota::new(store);
/// # Ok(())
/// # }
/// # example().unwrap();
/// ```
#[cfg(feature = "memory")]
pub use runlimit_memory as memory;

/// Authenticated HTTP assembly, selected with the `axum` feature.
#[cfg(feature = "axum")]
pub mod http;

/// Low-level native Runlimit transport re-exports (`native-http`, `native-axum`).
/// Does not provide `http` auth/admission guarantees; callers own key, response, and draft
/// header contracts.
#[cfg(any(feature = "native-http", feature = "native-axum"))]
pub mod native_transport {
    /// Re-exported native Axum admission layer (`native-axum` feature); caller supplies
    /// subject-key extraction and rejection mapping.
    ///
    /// ```
    /// use batter_runlimit::native_transport::axum::RateLimitRejection;
    /// use runlimit_core::Denial;
    ///
    /// fn status<K, B>(rejection: RateLimitRejection<K, B>) -> u16 {
    ///     match rejection {
    ///         RateLimitRejection::Key(_) => 400,
    ///         RateLimitRejection::Denied(Denial::QuotaExceeded(_)) => 429,
    ///         RateLimitRejection::Denied(Denial::StorageCapacity { .. }) => 503,
    ///         RateLimitRejection::Backend(_) => 503,
    ///     }
    /// }
    /// let _: fn(RateLimitRejection<(), ()>) -> u16 = status;
    /// ```
    #[cfg(feature = "native-axum")]
    pub use runlimit_axum as axum;
    /// Re-exported native HTTP decision metadata (`native-http` feature); caller chooses the
    /// policy name and response.
    ///
    /// ```
    /// use batter_runlimit::native_transport::http::draft_12;
    /// use runlimit_core::{Allowance, FixedWindowPolicy, PolicyId, RateLimitPolicy, ScopeId};
    /// use std::time::Duration;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let policy = FixedWindowPolicy::new(
    ///     PolicyId::new("example.read")?,
    ///     ScopeId::new("owner")?,
    ///     5,
    ///     Duration::from_secs(60),
    /// )?;
    /// let (name, value) = draft_12::quota_policy("reads", &policy)?;
    /// assert_eq!(name.as_str(), "ratelimit-policy");
    /// assert_eq!(value.to_str()?, "\"reads\";q=5;w=60");
    ///
    /// let allowance = Allowance::new(policy.quota(), 4, Duration::from_millis(59_500))?;
    /// let (name, value) = draft_12::service_limit("reads", allowance)?;
    /// assert_eq!(name.as_str(), "ratelimit");
    /// assert_eq!(value.to_str()?, "\"reads\";a=4");
    /// # Ok(())
    /// # }
    /// # example().unwrap();
    /// ```
    #[cfg(feature = "native-http")]
    pub use runlimit_http as http;
}
