//! Batter's public facade over [`batter_core`] and optional feature-gated adapters.
//! Cooperative cancellation and deadlines drop futures without undoing external effects.
//! Install `redacting_panic_hook` before runtime startup; match exchange outcomes exhaustively.
//!
//! ```no_run
//! #[tokio::main]
//! async fn main() {
//!     std::panic::set_hook(batter::redacting_panic_hook());
//!     // Parse arguments, load configuration and initialize tracing after it.
//! }
//! ```
//!
//! ```no_run
//! #![deny(unused_must_use)]
//! use batter::{BoxError, lifecycle::RunningSupervisor};
//!
//! async fn finish(running: &RunningSupervisor) -> Result<(), BoxError> {
//!     running.wait_checked().await?;
//!     Ok(())
//! }
//! ```
//!
//! ```
//! use batter::operation::OperationContext;
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let context = batter::operation::OperationOwner::new(Duration::from_secs(2))?.into_context();
//! let value = context.run("example.read", |_scope| async {
//!     Ok::<_, std::io::Error>(42)
//! }).await?;
//! assert_eq!(value, 42);
//! # Ok(())
//! # }
//! ```
//!
//! `RetryOptions::with_attempt_maximum` caps each attempt anew. Backoff can exceed
//! that cap. If the delay would exhaust the shared deadline, `RetryExecutionError::Stopped`
//! preserves the provider error with `StopReason::InsufficientBudget`.
//!
//! ```no_run
//! use batter::operation::OperationContext;
//! use batter::retry::{
//!     ReplaySafety, RetryDecision, RetryExecutionError, RetryOptions, RetryPolicy,
//!     execute_with_options,
//! };
//! use std::time::Duration;
//!
//! # async fn example(context: &OperationContext) -> Result<u32, Box<dyn std::error::Error>> {
//! let policy = RetryPolicy::new(3, Duration::from_millis(10), Duration::from_millis(40))?;
//! let options = RetryOptions::new().with_attempt_maximum(Duration::from_millis(200))?;
//! match execute_with_options(
//!     context,
//!     "upstream.read",
//!     ReplaySafety::Idempotent,
//!     &policy,
//!     options,
//!     |_attempt| async { Ok::<u32, std::io::Error>(7) },
//!     |_| RetryDecision::Retry,
//! )
//! .await
//! {
//!     Ok(v) => Ok(v),
//!     Err(RetryExecutionError::AttemptDeadlineExceeded { .. }) => Err("attempt timed out".into()),
//!     Err(RetryExecutionError::Interrupted { .. }) => Err("interrupted".into()),
//!     Err(RetryExecutionError::Stopped { error, .. }) => Err(error.into()),
//!     Err(_) => Err("retry failed".into()),
//! }
//! # }
//! ```

#![forbid(unsafe_code)]

pub use batter_core::*;

/// Synchronous envelope encryption, stable MAC keys, and unkeyed digest comparison.
/// The `at-rest` feature re-exports [`batter_at_rest`] with identical type identity.
///
/// ```
/// use batter::at_rest::{
///     Context, Envelope, KeyId, Keyring, SealedPayloadRef, SecretKey, constant_time_eq,
/// };
///
/// # fn example() -> Result<(), batter::at_rest::Error> {
/// let old_id = KeyId::new("k1")?;
/// let new_id = KeyId::new("k2")?;
/// let keyring = Keyring::new(new_id.clone(), [
///     (old_id, SecretKey::from_bytes([7_u8; 32])),
///     (new_id, SecretKey::from_bytes([9_u8; 32])),
/// ])?;
/// let ctx = Context::for_row("svc", "record", b"tenant-1", b"rec-1", "v1")?;
/// let sealed = keyring.seal(&ctx, b"secret")?;
/// let rotated = Envelope::decode(&keyring.rewrap_envelope(&ctx, sealed.envelope())?.encode())?;
/// let opened = keyring.open(&ctx, SealedPayloadRef::new(&rotated, sealed.ciphertext())?)?;
/// assert!(constant_time_eq(opened.as_slice(), b"secret"));
/// # Ok(())
/// # }
/// # example().unwrap();
/// ```
#[cfg(feature = "at-rest")]
pub mod at_rest {
    pub use batter_at_rest::*;
}

/// Send once with `outbound-http`. `Client::new` owns connection setup for [`batter_outbound_http`].
/// Use `send_in` for one operation or `send_decided_in` to check permission after connecting.
/// The `low_level` sends take an absolute `Instant` without cancellation.
///
/// ```no_run
/// use batter::outbound_http::{
///     Client, ConnectTimeout, Exchange, Origin, ResponseLimit, http::Method,
/// };
/// use std::time::Duration;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let client = Client::new(
///     Origin::https("https://provider.example")?,
///     ConnectTimeout::new(Duration::from_secs(5))?,
/// )?;
/// let request = client.request(Method::POST, ["v1", "effects"]).prepare()?;
/// let context = batter::operation::OperationOwner::new(Duration::from_secs(10))?.into_context();
/// let phases = context.reserve_finalization(Duration::from_millis(500))?;
/// match request.send_in(phases.work(), ResponseLimit::new(64 * 1024)?).await {
///     Exchange::NotStarted(_) | Exchange::NotDispatched(_) => {}
///     Exchange::Unknown(_) | Exchange::PartialResponse(_) => {}
///     Exchange::Responded(response) => {
///         let _reply = (response.status(), response.body().as_slice());
///     }
/// }
/// # Ok(())
/// # }
/// ```
///
/// Check a release policy after connecting. A connection failure skips the callback.
/// Only `Verdict::Allow` permits a send. `Verdict::Refuse` leaves the request unsent.
/// For a complete reply match `Handed::Responded`. Exceeding `ResponseLimit` yields `PartialResponse`.
///
/// ```
/// use batter::outbound_http::{
///     Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, Verdict,
///     http::Method,
/// };
/// use std::time::Duration;
///
/// # async fn publishing_enabled(_: &batter::operation::OperationContext) -> bool { false }
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), batter::BoxError> {
/// # use tokio::io::AsyncReadExt;
/// # let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
/// # let address = listener.local_addr()?;
/// let client = Client::new(
///     Origin::loopback(address)?,
///     ConnectTimeout::new(Duration::from_secs(2))?,
/// )?;
/// let request = client.request(Method::POST, ["v1", "publish"]).prepare()?;
/// let context = batter::operation::OperationOwner::new(Duration::from_secs(5))?.into_context();
/// let limit = ResponseLimit::new(64 * 1024)?;
/// let outcome = request.send_decided_in(&context, limit, async |decision| {
///     if publishing_enabled(&decision).await {
///         Verdict::Allow(())
///     } else {
///         Verdict::Refuse("publication paused")
///     }
/// }).await;
/// # assert!(matches!(&outcome, DecidedExchange::Refused(..)));
/// # let (mut peer, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await??;
/// # let read = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut [0])).await??;
/// # assert_eq!(read, 0);
/// match outcome {
///     DecidedExchange::NotAsked(_)
///     | DecidedExchange::Undecided(_)
///     | DecidedExchange::Refused(_, _)
///     | DecidedExchange::AllowedUnsent(_, _) => { /* no request bytes sent */ }
///     DecidedExchange::Handed(_, Handed::Unknown(_) | Handed::PartialResponse(_)) => {
///         // The provider may have published. Reconcile before trying again.
///     }
///     DecidedExchange::Handed(_, Handed::Responded(response)) => {
///         let _reply = (response.status(), response.body().as_slice());
///     }
/// }
/// # Ok(())
/// # }
/// ```
///
/// ```compile_fail,E0432
/// use batter::outbound_http::send;
/// ```
#[cfg(feature = "outbound-http")]
pub mod outbound_http {
    pub use batter_outbound_http::*;
}

/// Axum request, browser, readiness, and serving boundaries (enabled by `axum`).
/// Exposes sealed `HttpBoundary`/`ProbeBoundary` builders and `low_level` middleware helpers.
///
/// ```
/// let _: Option<batter::axum::RequestPolicy> = None;
/// ```
///
/// ```
/// let _: fn(batter::axum::ProbePath) -> batter::axum::ProbeBoundary =
///     batter::axum::ProbeBoundary::liveness;
/// ```
///
/// ```
/// use axum::{body::Body, extract::Request, http::StatusCode, routing::get};
/// use batter::{
///     axum::{
///         GuardedRouter, HttpBoundary, InProcessRefusal, RequestPolicy,
///         ResponseConstructionBudget,
///     },
///     lifecycle::ShutdownHandle,
/// };
/// use std::time::Duration;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let (control, approval) = ShutdownHandle::new_with_readiness_approval();
/// approval.approve();
/// let budget = ResponseConstructionBudget::new(Duration::from_secs(1))?;
/// let client = HttpBoundary::new(RequestPolicy::new(control.operation_admission(), budget))
///     .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
///     .await?
///     .in_process();
/// let request = Request::builder().uri("/work").body(Body::empty())?;
/// let response = client.request(request).await;
/// assert_eq!(response.status(), StatusCode::OK);
/// assert!(response.extensions().get::<InProcessRefusal>().is_none());
/// # Ok(()) }
/// ```
///
/// ```
/// let _: fn(
///     &mut batter::lifecycle::Supervisor,
///     &'static str,
///     tokio::net::TcpListener,
///     ::axum::Router,
/// ) -> Result<(), batter::RegistrationError> = batter::axum::low_level::register_http_in;
/// ```
///
/// ```compile_fail,E0432
/// use batter::axum::register_http_in;
/// ```
#[cfg(feature = "axum")]
pub mod axum {
    pub use batter_axum::*;
}

/// Native SQLx PostgreSQL transaction, snapshot, verification, and pool disposition APIs.
/// Enabled by `sqlx`; nested `test_support` additionally requires `sqlx-test-support`.
/// [`db.run_atomic_in`](sqlx::PgProfiledPool::run_atomic_in) keeps the profile. `run_atomic_in(db.pool(), …)` resets it.
///
/// ```no_run
/// use batter::cleanup::CleanupStack;
/// use batter::operation::OperationContext;
/// use batter::sqlx::{PgLease, PgSessionProfile, PgSessionTimeouts, pool_in};
/// use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
/// use std::time::Duration;
///
/// # async fn example(ctx: &OperationContext) -> Result<(), batter::BoxError> {
/// let _: Option<PgLease> = None;
/// let mut cleanup = CleanupStack::new();
/// // service_login needs permission to SET ROLE app.
/// let opts = PgConnectOptions::new().username("service_login");
/// let timeouts = PgSessionTimeouts::new(
///     Duration::from_secs(30),
///     Duration::from_secs(5),
///     Duration::from_secs(10),
///     Duration::from_secs(60),
/// )?;
/// let profile =
///     PgSessionProfile::for_connect_options(&opts, "app", vec!["public".into()], timeouts)?
///         .with_application_name("records-service")?;
/// let db = pool_in(cleanup.reserve("postgres.pool")?, PgPoolOptions::new(), opts, profile)?;
/// let _ = db.run_atomic_in(ctx, "records.write", async |scope| {
///     scope.application(async |sql| {
///         sqlx::query("SELECT 1").execute(sql.executor()).await
///     }).await
/// }).await?;
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "sqlx")]
pub mod sqlx {
    pub use batter_sqlx::*;

    /// External-harness fixture ownership for SQLx tests.
    #[cfg(feature = "sqlx-test-support")]
    pub mod test_support {
        pub use batter_sqlx::test_support::*;
    }
}

/// Runledger initialization, phased job adapters, and native settlement translation.
/// Enabled by `runledger` (also exposes [`crate::sqlx`] and [`crate::runledger::run_atomic`]).
///
/// ```
/// use batter::runledger::native::core::jobs::{
///     JobCompletion, JobExecutionError, JobFailure, JobType,
/// };
/// use batter::runledger::native::core::prelude::async_trait;
/// use batter::runledger::native::runtime::catalog::JobCatalog;
/// use batter::runledger::{
///     JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler,
/// };
/// use serde_json::Value;
/// use std::time::Duration;
///
/// struct Count;
/// #[async_trait]
/// impl PhasedJobHandler for Count {
///     type Output = u64;
///     type Error = JobExecutionError;
///     fn job_type(&self) -> JobType<'static> { JobType::new("example.count") }
///     async fn work(&self, scope: JobWork<'_>, _: Value) -> Result<u64, Self::Error> {
///         scope.execution().save_checkpoint(&1_u64).await?;
///         Ok(2)
///     }
///     async fn finalize(&self, scope: JobFinalization<'_, u64, Self::Error>)
///         -> Result<JobCompletion, Self::Error> {
///         if let Ok(count) = scope.work().classify() {
///             scope.execution().save_checkpoint(count).await?;
///         }
///         Ok(JobCompletion::success())
///     }
///     fn failed(&self, _: PhasedJobFailure<u64, Self::Error>) -> JobFailure {
///         // This example chooses terminal policy for every failed invocation.
///         JobFailure::terminal("example.count_failed", "Count phases failed.")
///     }
/// }
/// let catalog = JobCatalog::new()
///     .handler(PhasedJob::new(Count, Duration::from_millis(300))?);
/// # let _ = catalog;
/// # Ok::<(), batter::ConfigurationError>(())
/// ```
///
/// ```
/// let _: Option<batter::runledger::NativeReport> = None;
/// let _: Option<batter::runledger::JobPhasesRejection> = None;
/// let _: fn(batter::sqlx::PgScopeError<()>) -> batter::runledger::PgScopeError<()> = |e| e;
/// let _: Option<batter::sqlx::PgSession<'_>> = None;
/// let _: Option<batter::runledger::native::core::jobs::JobType<'static>> = None;
/// let _: Option<batter::runledger::native::postgres::SchemaCompatibilityError> = None;
/// let _: Option<batter::runledger::native::runtime::config::JobsConfig> = None;
/// ```
#[cfg(feature = "runledger")]
pub mod runledger {
    pub use batter_runledger::*;

    /// Drive one job handler in tests without a worker, queue, or database.
    /// Enabled by `runledger-test-support`; select only in `[dev-dependencies]`.
    ///
    /// ```
    /// use batter::runledger::native::core::jobs::{
    ///     JobCompletion, JobExecutionError, JobFailure, JobType,
    /// };
    /// use batter::runledger::native::core::prelude::async_trait;
    /// use batter::runledger::test_support::{HandlerExit, HandlerInvocation};
    /// use batter::runledger::{
    ///     JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler,
    /// };
    /// use serde_json::Value;
    /// use std::time::Duration;
    ///
    /// struct Count;
    /// #[async_trait]
    /// impl PhasedJobHandler for Count {
    ///     type Output = u64;
    ///     type Error = JobExecutionError;
    ///     fn job_type(&self) -> JobType<'static> { JobType::new("example.count") }
    ///     async fn work(&self, scope: JobWork<'_>, _: Value) -> Result<u64, Self::Error> {
    ///         scope.execution().save_checkpoint(&1_u64).await?;
    ///         Ok(2)
    ///     }
    ///     async fn finalize(&self, scope: JobFinalization<'_, u64, Self::Error>)
    ///         -> Result<JobCompletion, Self::Error> {
    ///         if let Ok(count) = scope.work().classify() {
    ///             scope.execution().save_checkpoint(count).await?;
    ///         }
    ///         Ok(JobCompletion::success())
    ///     }
    ///     fn failed(&self, _: PhasedJobFailure<u64, Self::Error>) -> JobFailure {
    ///         // This example chooses terminal policy for every failed invocation.
    ///         JobFailure::terminal("example.count_failed", "Count phases failed.")
    ///     }
    /// }
    /// # tokio::runtime::Builder::new_current_thread().enable_time().build()?.block_on(async {
    /// let handler = PhasedJob::new(Count, Duration::from_millis(300))?;
    /// let run = HandlerInvocation::new(Duration::from_secs(5))?
    ///     .execute(&handler, serde_json::json!({})).await;
    /// assert!(matches!(run.exit, HandlerExit::Returned(Ok(_))));
    /// assert_eq!(run.persisted.checkpoint, Some(serde_json::json!(2)));
    /// assert!(run.exit_hook_panics.is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(()) })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(feature = "runledger-test-support")]
    pub mod test_support {
        pub use batter_runledger::test_support::*;
    }
}

/// Runlimit quota admission, backends, and HTTP/error bridges (enabled by `runlimit`).
/// Select storage (`runlimit-memory`, `runlimit-postgres`) and HTTP bridge features as needed.
/// Distinguish `RunResult::Rejected` (429) from `RunResult::StorageCapacity` (503).
///
/// ```
/// let _: Option<batter::runlimit::EmptyChecks> = None;
/// let _: Option<batter::runlimit::native::PolicyId> = None;
/// ```
///
/// ```no_run
/// # #[cfg(feature = "runlimit-memory")]
/// # async fn example(ctx: &batter::operation::OperationContext) -> Result<(), batter::BoxError> {
/// use batter::runlimit::memory::{MemoryStore, MemoryStoreConfig};
/// use batter::runlimit::native::{Check, FixedWindowPolicy, KeyHasher, PolicyId, ScopeId};
/// use batter::runlimit::{Checks, Quota, RunResult};
/// use std::{convert::Infallible, time::Duration};
///
/// let policy = FixedWindowPolicy::new(
///     PolicyId::new("api.read")?,
///     ScopeId::new("tenant")?,
///     5,
///     Duration::from_secs(60),
/// )?;
/// let hasher = KeyHasher::new([7_u8; 32])?;
/// let quota = Quota::new(MemoryStore::new(MemoryStoreConfig::new(1024)?));
/// let checks = [Check::new(hasher.hash_for(&policy, "tenant-a"))];
/// match quota.run(ctx, Checks::new(&checks)?, |_| async { Ok::<_, Infallible>(()) }).await {
///     RunResult::Admitted { work: Ok(()), .. } => {}
///     RunResult::Rejected { .. } => {}
///     RunResult::StorageCapacity { .. } | RunResult::Backend { .. } => {}
///     RunResult::Interrupted { .. } | RunResult::Admitted { work: Err(_), .. } => {}
/// }
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "runlimit")]
pub mod runlimit {
    pub use batter_runlimit::*;
}

/// Generic scripted outcomes and body/cleanup result combination for tests (`test-support`).
///
/// ```
/// let _: Option<batter::test_support::Script<(), ()>> = None;
/// ```
#[cfg(feature = "test-support")]
pub mod test_support {
    pub use batter_test_support::*;
}

/// Optional bounded OTLP metrics adapter, driven by protected service completion.
#[cfg(feature = "otlp")]
pub use batter_otlp as otlp;

#[cfg(test)]
mod tests {
    use super::{BoxError, ConfigurationError, RegistrationError, lifecycle, operation};

    #[test]
    fn legacy_root_types_are_available_through_the_facade() {
        let _: fn(ConfigurationError) -> BoxError = BoxError::from;
        let _: fn(RegistrationError) -> BoxError = BoxError::from;
        let _: Option<operation::Interruption> = None;
        let _: Option<lifecycle::Readiness> = None;
    }
}
