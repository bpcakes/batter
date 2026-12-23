# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

**Added:** `batter_sqlx::PgSessionProfile::with_kept_prepared_statements` (also via `batter::sqlx`) opts a `PgProfiledPool` into keeping SQLx's prepared statements when a connection is returned, on the servers that also keep routine plans, so a repeated query costs one round trip instead of two. Profiles without it still clear them. Read [Prepared statements kept between checkouts](crates/batter-sqlx/README.md#prepared-statements-kept-between-checkouts) before you turn it on.

**Added:** `batter_sqlx::PgProfiledPool::run_atomic_sql_in` (also via `batter::sqlx`) runs one SQL scope as a whole atomic workflow. On default `min_connections == 0` pools, one message verifies an idle session, begins the transaction and opens the scope, saving two round trips over `run_atomic_in` (`min_connections > 0` pools verify via `acquire()` first to avoid SQLx's 300 s detached maintenance task on idle refusal, still saving one round trip). Pre-callback opening failures return `PgAtomicError::Begin`; replaceable idle session, fatal termination or transport failures log a redacted warning under `batter_sqlx::pool` and retry once via `acquire()` within one `acquire_timeout` (losing queue position; idle opening timeouts log and return `PoolTimedOut`, non-session errors such as read-only recovery `0A000` or `25006` fail fast, and SQLx's `before_acquire` / slow-acquire logs do not run on the idle fast path). Once the callback runs, commit, rollback and uncertainty outcomes match `run_atomic_in`. Use it where a workflow calls `scope.application` once.

**Changed:** on verified PostgreSQL 18.6–18.x, 19.1+ and 20.0+ releases, `batter_sqlx` `PgProfiledPool` release resets and `PgSessionProfile::reset_and_apply` (also via `batter::sqlx`) no longer run `DISCARD PLANS`, so statements inside PL/pgSQL and SQL routines keep their plans when a profiled connection is reused. Upgrading PostgreSQL across 18.6 activates plan retention automatically with no code change. Older servers, PostgreSQL 19.0 (which shares SQLx's `190000` startup version with `19beta*`), prereleases, hardened `DISCARD ALL` fallbacks, initial pool connections, and retiring raw-`PgPool` runners still discard plans (before 18.6 PostgreSQL kept applying row-level security policies after role membership, attribute, or database ownership changes — CVE-2026-14666). Client and server prepared statements are still cleared by default. Read [Plans kept between checkouts](crates/batter-sqlx/README.md#plans-kept-between-checkouts) before you upgrade.

**Breaking:** `batter_sqlx::verification::PolicyError` (also via `batter::sqlx::verification`) adds `PolicyError::AuthorityInputs { limit, count }`, returned (inside `ManifestError::Policy` for exact-role manifests) when authority inputs exceed the limit; it displays as "authority policy has {count} inputs, over its capacity of {limit}" with the diagnostic code `sqlx.verification_policy_authority_inputs`. `PolicyError::AuthorityCapacity` now covers only the 32-entry allowance lists and the 10,000-row migration and schema-inspection lists. Update an exhaustive `match` on `PolicyError` (including one reached through `ManifestError::Policy`) by adding a `PolicyError::AuthorityInputs { limit, count }` arm; code that matched `AuthorityCapacity` and alerts or telemetry keyed on `sqlx.verification_policy_authority_capacity` for oversized policies or manifests should update to `AuthorityInputs { .. }` / `sqlx.verification_policy_authority_inputs`. `count - limit` is the excess observed at the rejecting stage (exact for policy validation and generated-policy preflight, `1` when bounded iteration stops early at `limit + 1`, and declaration or expansion counts for earlier manifest preflights, which can differ from the normalized policy's count). One limit now governs both exact-role manifests and authority policies, raised from 10,000 to 20,000 inputs: on the measured routine-heavy exact-role workload, compile and verification scale linearly here and stay well below the ~55,000-input point where verification's separate 10,000-row per-query catalog bound refuses that shape, though catalog-row-heavy shapes (such as many relation ACLs, columns, or zero-argument `PUBLIC` routines) can still hit `VerificationError::CatalogCapacity` even after compiling.

**Breaking:** `batter_runlimit::RunResult` (also via `batter::runlimit::RunResult`) moves bounded storage-capacity exhaustion out of `RunResult::Rejected` into `RunResult::StorageCapacity { index, batch_size, retry_after }` (which prevents factory invocation even under `QuotaMode::Shadow`) and narrows `RunResult::Rejected.denial` from `Denial` to `QuotaDenial`. Map `RunResult::Rejected` to HTTP `429` (`denial.retry_after()`) and `RunResult::StorageCapacity` to HTTP `503` (with optional `retry_after`), and audit any wildcard `matches!(..., RunResult::Rejected { .. })` checks; `RunResult`'s `Debug` implementation now redacts `T`, `E`, and `B` payloads without requiring `Debug` bounds. Likewise, `batter_runlimit::attempts::AttemptError` (also via `batter::runlimit::attempts::AttemptError`) narrows `AttemptError::Denied` from `AttemptDenial` to `LeaseDenial` (`Busy` / `Backoff`) and moves capacity exhaustion into `AttemptError::StorageCapacity`. Upstream `runlimit_core::Denial` and `runlimit_core::attempts::AttemptDenial` are unchanged.

**Added:** `batter_sqlx::PgProfiledPool` (also via `batter::sqlx`) now provides inherent profile-preserving atomic methods (`run_atomic`, `run_atomic_in`, `run_atomic_with`, `run_atomic_with_in`, `run_atomic_fail_fast_with`, and `run_atomic_fail_fast_with_in`), mirroring the `&PgProfiledPool` free runners without repeating fresh-connection resets. `PgSessionProfile` adds `for_connect_options` (snapshotting `options.get_username()` as `login_role`) and `with_application_name`, and both `with_application_name` and `with_setting("application_name", ...)` now enforce PostgreSQL's printable-ASCII, 63-byte round-trip limit at construction.

**Breaking:** each catalog query of `batter_sqlx::verification` (also via `batter::sqlx::verification`) may now return 100,000 rows instead of 10,000. More rows return the new `VerificationError::CatalogRows { catalog, limit }`, which displays as "PostgreSQL verification catalog capacity exceeded: {catalog} returned more than {limit} rows" and keeps the diagnostic code `sqlx.verification_catalog_capacity`. `VerificationError::CatalogCapacity` now covers only the managed-object, `SECURITY DEFINER` settings size and parameter-name bounds. Add a `CatalogRows` arm to an exhaustive `match` on `VerificationError`.

**Breaking:** `batter_core::lifecycle::Supervisor::start_unapproved` (also via `batter::lifecycle`) now returns `Result<UnapprovedSupervisor, EmptySupervisorError>` when no components or process capacity are registered (`EmptySupervisorError` implements `RedactedDiagnostic` with `"shutdown.empty_supervisor"` and exposes `into_supervisor()` / `into_cleanup()` to recover pending finalizers; `Supervisor::is_empty()` is now public). Propagate with `?` after registering a component or process capacity, or use `ShutdownHandle::new_with_readiness_approval()` for standalone readiness; `Supervisor::start` and `Startup` continue reporting `ShutdownCause::EmptySupervisor` after cleanup.

**Breaking:** `batter_outbound_http` (also via `batter::outbound_http`) splits incomplete responses into `Exchange::PartialResponse(PartialResponse)` and `Handed::PartialResponse(PartialResponse)` with flat `IncompleteBody::{TooLarge, Deadline, Cancelled, Transport}`, removing `Body` and `BodyFailure`. `Response::body()` and `Response::into_parts()` now return redacted `ResponseBody` (use `.as_slice()`, `.as_bytes()`, or `.into_bytes()` for raw bytes), and incomplete-body labels changed from `responded.body_*` / `handed.responded.body_*` to `partial_response.*` / `handed.partial_response.*`. Bare-`Instant` `PreparedRequest::send` and `PreparedRequest::send_decided` moved to `batter_outbound_http::low_level::{send, send_decided}`; use `PreparedRequest::send_in` / `send_decided_in` with an `OperationContext` when `operation` is enabled. See [ADR-015](docs/adr/015-outbound-transport-evidence.md#response-completeness-and-cancellation-boundary-2026-12-16).

**Changed:** `runlimit_postgres` (also via `batter::runlimit::postgres`) now
returns `CheckError::DefinitelyNotConsumed(sqlx::Error)` (with
`ConsumptionStatus::NotConsumed`) and `MaintenanceError::Database(sqlx::Error)`
(with `may_have_removed_rows() == false`) on pre-commit `PostgreSQL` `55P03`
(`lock_not_available`) lock timeouts, keeping the native `sqlx::Error` and its
SQLSTATE readable through `std::error::Error::source()` with a reusable
connection instead of `TimedOutBeforeCommit` (`batter-ws11`). Public types and
signatures remain source-compatible, but code matching `TimedOutBeforeCommit`
for lock waits behaves differently; `batter*` crates remain pre-release
(`0.0.1`, unpublished), while published pre-1.0 `runlimit-postgres` (`0.4.0`)
treats this runtime classification change as a minor bump (`0.5.0`) at its next
release.

**Added:** `batter_sqlx::run_atomic_profiled_pool`,
`run_atomic_profiled_pool_with`, and `run_atomic_profiled_pool_fail_fast_with`
(also via `batter::sqlx`) accept `&PgProfiledPool` directly without repeating
the pool's fresh-connection reset. `runledger_postgres::run_atomic`,
`run_atomic_with`, and `run_atomic_fail_fast_with` now route through these
runners.

**Added:** `batter_at_rest::Error`, every public `runlimit-core` error and
`runledger_core::jobs::JobExecutionError` implement `batter::RedactedDiagnostic`.
The facade exposes these error types under `batter::at_rest`,
`batter::runlimit::native` and `batter::runledger::native::core`. See
[ADR-016](docs/adr/016-batter-internal-packages.md).

**Breaking:** The unreleased `batter::runledger::job_execution_diagnostic_cause`
and the inherent `PhasedJobFailure<T, JobExecutionError>::diagnostic_cause` are
removed. Call the `RedactedDiagnostic::diagnostic_cause` trait method instead,
with `use batter::RedactedDiagnostic;` in scope.

**Added:** `PreparedRequest::send_decided` (and `send_decided_in` behind
feature `operation`, also via `batter::outbound_http`) runs an application
decision inside the outbound exchange after connection setup and before
handoff, returning exhaustive `DecidedExchange` evidence (`batter-0naj.1`).
See [ADR-015](docs/adr/015-outbound-transport-evidence.md#decision-gate-placement-2026-11-30).

**Breaking:** `batter_at_rest::MacKey::derive_hkdf` (re-exported as
`batter::at_rest::MacKey::derive_hkdf` under feature `at-rest`) now returns
`Result<Self, Error>` instead of `Self` and rejects empty `input_key_material`
with `Error::InvalidMacKey`. See the `Migration:` note in
[mac.rs](crates/batter-at-rest/src/mac.rs).

**Added:** `batter_at_rest::constant_time_eq` (re-exported as
`batter::at_rest::constant_time_eq` under feature `at-rest`) compares two byte
slices without an HMAC key via `ctutils::CtEq`, returning `false` when lengths
differ without inspecting content bytes (`batter-2pkp`). See
[mac.rs](crates/batter-at-rest/src/mac.rs) for its target-dependent timing and
length boundary.

**Breaking:** The SQLx adapter removed raw executor dispatch from
`PgNativeQuery`. The replacement methods carry the before/after examples.
[Transactional scopes](crates/batter-sqlx/src/native_query/scope.rs),
[pooled queries](crates/batter-sqlx/src/pooled_query.rs), and
[decision reads](crates/batter-sqlx/src/decision_read.rs).
