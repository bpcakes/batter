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
//! Two-phase work with a reserved finalization budget (`PhasedOperation`): work runs under
//! `total - reserve` and is dropped on expiry before finalization runs inside the remaining
//! total budget. Inspect outcomes directly via `value()`, `work_error()`, and `is_finalization_ok()`.
//!
//! ```
//! use batter::operation::{OperationOwner, PhasedOperation};
//! use std::time::Duration;
//!
//! # #[derive(Debug)] enum WorkErr { Invalid, Store }
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), batter::ConfigurationError> {
//! let owner = OperationOwner::new(Duration::from_secs(2))?;
//! let op = PhasedOperation::new(
//!     owner.context(),
//!     Duration::from_millis(250),
//!     async move |_work_ctx| Ok::<u64, WorkErr>(7),
//!     async move |finalization| match finalization.work().value() {
//!         Some(&count) => Ok::<u64, WorkErr>(count),
//!         None => Ok(0),
//!     },
//! )?;
//! let success = op.start().wait().await.expect("phased operation succeeded");
//! assert_eq!(*success.work(), 7);
//! let failed = PhasedOperation::new(
//!     owner.context(),
//!     Duration::from_millis(250),
//!     async move |_work_ctx| Err::<u64, WorkErr>(WorkErr::Invalid),
//!     async move |finalization| Ok::<u64, WorkErr>(finalization.work().value().copied().unwrap_or(0)),
//! )?
//! .start()
//! .wait()
//! .await
//! .expect_err("invalid work fails overall");
//! assert!(matches!(failed.work_error(), Some(WorkErr::Invalid)) && failed.is_finalization_ok());
//! # Ok(()) }
//! ```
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
///     Context, Envelope, FormatPolicy, KeyId, Keyring, SealedPayloadRef, SecretKey,
///     constant_time_eq,
/// };
///
/// # fn example() -> Result<(), batter::at_rest::Error> {
/// let old_id = KeyId::new("k1")?;
/// let new_id = KeyId::new("k2")?;
/// let keyring = Keyring::new(
///     new_id.clone(),
///     [
///         (old_id, SecretKey::from_bytes([7_u8; 32])),
///         (new_id, SecretKey::from_bytes([9_u8; 32])),
///     ],
///     FormatPolicy::V2Only,
/// )?;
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

/// Send-once outbound provider HTTP exchange with exhaustive transport evidence.
/// Enabled by `outbound-http`, re-exporting [`batter_outbound_http`] with `operation` support;
/// use `send_in` / `send_decided_in` (`low_level` holds uncancelled bare-`Instant` sends).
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
///         let _body = response.body().as_slice();
///     }
/// }
/// # Ok(())
/// # }
/// ```
///
/// ```no_run
/// use batter::outbound_http::{
///     Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, Verdict,
///     http::Method,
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
/// let limit = ResponseLimit::new(64 * 1024)?;
/// match request
///     .send_decided_in(phases.work(), limit, async |decision| {
///         let _ = decision;
///         Verdict::<(), &str>::Allow(())
///     })
///     .await
/// {
///     DecidedExchange::NotAsked(_)
///     | DecidedExchange::Undecided(_)
///     | DecidedExchange::Refused(_, _)
///     | DecidedExchange::AllowedUnsent(_, _) => {}
///     DecidedExchange::Handed(_, Handed::Unknown(_) | Handed::PartialResponse(_)) => {}
///     DecidedExchange::Handed(_, Handed::Responded(response)) => {
///         let _body = response.body().as_slice();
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

/// Runledger initialization, phased job adapters, transactional intents, and worker lifecycle.
/// Enabled by `runledger` (also exposes [`crate::sqlx`]); common job, database, and worker
/// types are re-exported directly here while full native crates remain under [`runledger::native`].
///
/// ### 1. Phased job with reserved finalization, `settle_late`, and failure classification
///
/// ```
/// use batter::runledger::{
///     JobCompletion, JobExecutionError, JobFailure, JobFinalization, JobType, JobWork,
///     LateJobFinalization, LateJobSettlement, PhasedJob, PhasedJobFailure, PhasedJobHandler,
///     async_trait,
/// };
/// use serde_json::{Value, json};
/// use std::time::Duration;
///
/// #[derive(Debug)]
/// enum BatchError { InvalidPayload, WorkIncomplete, Execution(JobExecutionError) }
/// impl From<JobExecutionError> for BatchError {
///     fn from(err: JobExecutionError) -> Self { Self::Execution(err) }
/// }
///
/// struct BatchJob;
/// #[async_trait]
/// impl PhasedJobHandler for BatchJob {
///     type Output = u64;
///     type Error = BatchError;
///     fn job_type(&self) -> JobType<'static> { JobType::new("example.batch") }
///     async fn work(&self, scope: JobWork<'_>, payload: Value) -> Result<u64, Self::Error> {
///         scope.execution().save_checkpoint(&json!({ "stage": "started" })).await?;
///         payload.get("count").and_then(Value::as_u64).ok_or(BatchError::InvalidPayload)
///     }
///     async fn finalize(&self, scope: JobFinalization<'_, u64, Self::Error>)
///         -> Result<JobCompletion, Self::Error> {
///         if let Some(&count) = scope.work().value() {
///             scope.execution().save_checkpoint(&json!({ "stage": "settled", "count": count })).await?;
///             return Ok(JobCompletion::success());
///         }
///         let stage = if scope.work().interruption().is_some() { "interrupted" } else { "failed" };
///         scope.execution().save_checkpoint(&json!({ "stage": stage })).await?;
///         Err(BatchError::WorkIncomplete)
///     }
///     fn settle_late<'a>(&'a self, scope: LateJobFinalization<'a, u64>) -> LateJobSettlement<'a, Self::Error> {
///         scope.settle(async move |late| {
///             late.execution().save_checkpoint(&json!({ "stage": "late_settled", "count": late.value() })).await?;
///             Ok(JobCompletion::success())
///         })
///     }
///     fn failed(&self, failure: PhasedJobFailure<u64, Self::Error>) -> JobFailure {
///         match failure.work_error() {
///             Some(BatchError::InvalidPayload) => JobFailure::terminal("example.invalid", "invalid payload"),
///             _ if failure.is_work_timed_out() => JobFailure::timeout("example.timeout", "work timed out"),
///             _ => JobFailure::retryable("example.failed", "work incomplete"),
///         }
///     }
/// }
/// let _handler = PhasedJob::new(BatchJob, Duration::from_millis(250))?;
/// # Ok::<(), batter::ConfigurationError>(())
/// ```
///
/// ### 2. Transactional outbox (`pool_in` + `RunledgerDatabase` + `verify_schema` + `run_atomic` + `CleanupStack`)
///
/// ```no_run
/// use batter::BoxError;
/// use batter::cleanup::{CleanupBudget, CleanupReport, CleanupStack};
/// use batter::runledger::{
///     JobEnqueueIntent, JobType, PgAtomicError, PgAtomicUncertainty, PgSessionProfile,
///     PgSessionTimeouts, RunledgerDatabase, run_atomic, verify_schema,
/// };
/// use batter::sqlx::pool_in;
/// use serde_json::json;
/// use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
/// use std::time::Duration;
///
/// # enum WriteOutcome { Committed(i32), NotStarted, RolledBack(&'static str), Uncertain(PgAtomicUncertainty<i32, &'static str>) }
/// # async fn example(opts: PgConnectOptions) -> Result<(Result<WriteOutcome, BoxError>, CleanupReport), BoxError> {
/// let timeouts = PgSessionTimeouts::new(
///     Duration::from_secs(30), Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(60),
/// )?;
/// let profile = PgSessionProfile::for_connect_options(&opts, "app", vec!["public".into()], timeouts)?
///     .with_application_name("billing-service")?;
/// let mut cleanup = CleanupStack::new();
/// let close_budget = CleanupBudget::new(Duration::from_secs(2), Duration::from_secs(2), Duration::from_secs(2))?;
/// let profiled = pool_in(cleanup.reserve("pool")?, PgPoolOptions::new().max_connections(4), opts, profile)?;
/// let work: Result<WriteOutcome, BoxError> = async {
///     let db = RunledgerDatabase::from_profiled(profiled)?;
///     verify_schema(&db).await?;
///     let payload = json!({ "invoice_id": 1 });
///     let intent = JobEnqueueIntent::new(JobType::new("billing.notify"), &payload, "invoice-1");
///     match run_atomic(&db, async |mut scope| {
///         let id = scope.application(async |sql| {
///             sqlx::query_scalar::<_, i32>("INSERT INTO public.invoices VALUES ($1) RETURNING id")
///                 .bind(1_i32).fetch_one(sql.executor()).await
///         }).await.map_err(|_| "insert")?;
///         scope.record_required_job_enqueue_intent(&intent).await.map_err(|_| "intent")?;
///         Ok::<i32, &'static str>(id)
///     }).await {
///         Ok(id) => Ok(WriteOutcome::Committed(id)),
///         Err(PgAtomicError::Begin(_)) => Ok(WriteOutcome::NotStarted),
///         Err(PgAtomicError::Rejected(reason)) => Ok(WriteOutcome::RolledBack(reason)),
///         Err(PgAtomicError::Uncertain(uncertainty)) => Ok(WriteOutcome::Uncertain(uncertainty)),
///     }
/// }.await;
/// let report = cleanup.close(close_budget).await;
/// Ok((work, report))
/// # }
/// ```
///
/// ### 3. Managed worker startup (`Startup::protected` + `ApplicationError` + `register_in` + `wait_ready`)
///
/// ```no_run
/// use batter::BoxError;
/// use batter::cleanup::CleanupBudget;
/// use batter::lifecycle::{RunningSupervisor, ShutdownBudget, Supervisor};
/// use batter::operation::OperationOwner;
/// use batter::runledger::{JobHandler, JobRegistry, JobsConfig, RuntimeSupervisor, register_in};
/// use batter::startup::{ApplicationError, Startup};
/// use sqlx::PgPool;
/// use std::time::Duration;
///
/// # async fn example<H: JobHandler + 'static>(pool: PgPool, config: JobsConfig, handler: H) -> Result<RunningSupervisor, BoxError> {
/// let s = Duration::from_secs(1);
/// let cleanup = CleanupBudget::new(s, s, s)?;
/// let mut supervisor = Supervisor::new(ShutdownBudget::new(s * 5, s * 2, s * 2, cleanup)?);
/// let close_pool = pool.clone();
/// supervisor.on_cleanup("pool", move || async move { close_pool.close().await; Ok(()) })?;
/// let startup_ctx = OperationOwner::new(s * 5)?.into_context();
/// let register_ctx = OperationOwner::new(s * 5)?.into_context();
/// let starting = Startup::protected(supervisor, startup_ctx, cleanup, async move |scope| {
///     let mut registry = JobRegistry::new();
///     registry.register(handler);
///     let prepared = RuntimeSupervisor::builder(&pool, config)?
///         .with_registry(registry).prepare()?;
///     register_in(scope, "worker", register_ctx, prepared)?;
///     Ok::<(), ApplicationError>(())
/// }).start();
/// let running = starting.finish().await?;
/// if let Err(readiness) = running.status().wait_ready().await {
///     running.wait_checked().await?;
///     return Err(readiness.into());
/// }
/// Ok(running)
/// # }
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
/// fn _same_verify_schema(db: &batter::runledger::RunledgerDatabase, same: bool) {
///     let _ = if same {
///         batter::runledger::verify_schema(db)
///     } else {
///         batter::runledger::native::postgres::ensure_schema_compatible_after_idempotency_cutover(db)
///     };
/// }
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
        let _: BoxError = lifecycle::Readiness::Draining.into();
        assert_eq!(lifecycle::Readiness::Starting.to_string(), "starting");
        assert_eq!(lifecycle::Readiness::Ready.to_string(), "ready");
        assert_eq!(lifecycle::Readiness::Draining.to_string(), "draining");
        assert_eq!(lifecycle::Readiness::Stopped.to_string(), "stopped");
    }
}
