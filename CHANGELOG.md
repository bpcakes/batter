# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

**Added** `batter_axum::RequestPolicy::with_acknowledged_responses(rule)` preserves the ready responses of ordinary admission that a policy's rule acknowledges as durable writes, through a final-poll deadline or cancellation. The rule sees the method, matched route and response. Policies without one behave as before.

**Added** `batter_axum::RouteGroup::with_response_route` and `batter_axum::low_level::admit_response` accept handlers returning `AdmissionResponse`. Return `responder.acknowledge_response(response)` for a confirmed write that should survive a final-poll deadline or cancellation. Use `response.into()` for ordinary results and `responder.render_admission_response(reason)` for typed interruptions. Typed admission ignores copied or moved interruption metadata. Ordinary Axum handlers continue to use `responder.render(reason)`. To share the final observer and forward a decision across policies, use `low_level::admit_nested_response` with the enclosing responder.

**Fixed:** completion races in `batter_runlimit::Quota::run` (also via `batter::runlimit`) and `batter_axum` response-construction admission (`HttpBoundary` and `low_level::request_admission`, also via `batter::axum`). By default, when admitted quota work crosses the operation deadline or cancels its parent during a ready final poll, `Quota::run` now returns `RunResult::Admitted` with `Err(OperationError::Interrupted(_))` (preserving the spent grant and interruption telemetry) instead of accepting the late value or application error. When a guarded HTTP handler produces an ordinary response at or after its `ResponseConstructionBudget` deadline before the timeout timer wakes, admission now renders and records the interruption response while preserving interruptions already rendered by the handler. For durable effects, use `batter_runlimit::Checks::with_acknowledged_success` to preserve ready quota successes when the final poll begins within budget. Pending work still checks for interruption before resuming. `batter_axum::RequestInterruptionResponder::observe_admission_response` registers one observer for the selected response, including any replacement interruption. If admission has closed or the tracing dispatcher is borrowed, registration returns the callback unchanged. Retry or release it outside the borrow. For nested policies, register on the outer responder to see the outer decision. Neither check preempts synchronous code mid-poll or undoes external side effects.

**Breaking:** `batter_sqlx::verification` (also via `batter::sqlx::verification`) removes the fixed row cap on authority catalog discovery and ACL inspection. Authority verification reads catalogs 2,000 objects at a time in one `REPEATABLE READ` snapshot and transfers only the rights of `PUBLIC`, roles the session can reach, and roles the current user inherits (plus a single grant presence flag per parameter and all columns when an active superuser is present). The one-million evaluation-step limit is replaced by the operation's deadline (`OperationError::Interrupted`). `VerificationError::EvaluationCapacity` now covers more than 100,000 findings, 16 MiB of finding payload, or 256 MiB of discovered routine signatures. `VerificationError::CatalogRows { catalog, limit }` (`sqlx.verification_catalog_capacity`) covers the 100,000-row queries (`SECURITY DEFINER` settings and a SQLx ledger's columns); add an arm to exhaustive matches on `VerificationError`. Authority inputs and managed objects increase to 200,000 (were 20,000 and 10,000); managed catalog resolution reads up to 2,000 rows per fetch from one cursor snapshot, up to 2,000,000 rows and 256 MiB of routine signatures, managed source stays 64 MiB, migration history stays 10,000 rows, and current-database ownership (`pg_shdepend`) keeps its 100,000-row `Incomplete` (`UnsupportedSurface::OwnershipCatalog`) ceiling. `VerificationReport::capacity()` returns `CapacityUse { resource, used, limit }` for half-used fixed limits (compiled authority policy inputs, discovered routine-signature bytes, migration history rows, `SECURITY DEFINER` settings rows and bytes, reachable ownership rows, managed objects, managed source bytes, and managed ledger rows); log it before limits are reached.

**Fixed:** a deadline race in `batter_core::retry` and `batter::retry`.
When an attempt reaches its deadline during the final poll, the executor
now reports expiry (`AttemptDeadlineExceeded` for a strictly tighter attempt
cap, preserving any previous attempt error, or `Interrupted` with
`DeadlineExceeded`, retaining any returned error) instead of accepting a
success, returning `Stopped`, or classifying an error for another attempt. A
timeout does not undo external effects.

**Added:** `batter_sqlx::low_level::migrate_and_apply_with_late_triggers_allowing_no_tx_replay` (also via `batter::sqlx`): a managed apply whose grant callback runs before trigger DDL, while writers continue. The callback must only grant. Set a `lock_timeout` on the session: a timed-out lock upgrade retries in bounded rounds, and earlier timed-out lock waits fail. Managed apply also rewords the messages that blamed application SQL or the object source: `managed state changed during apply` (in diagnostics `managed object state changed during apply`) and `managed object identity did not match the apply plan`. Diagnostic codes are unchanged.

**Added:** `batter_sqlx::PgSessionProfile::with_kept_prepared_statements` (also via `batter::sqlx`) opts a `PgProfiledPool` into keeping SQLx's prepared statements when a connection is returned, on the servers that also keep routine plans, so a repeated query costs one round trip instead of two. Profiles without it still clear them. Read [Prepared statements kept between checkouts](crates/batter-sqlx/README.md#prepared-statements-kept-between-checkouts) before you turn it on.

**Added:** `batter_sqlx::PgProfiledPool::run_atomic_sql_in` (also via `batter::sqlx`) runs one SQL scope as a whole atomic workflow. On default `min_connections == 0` pools, one message verifies an idle session, begins the transaction and opens the scope, saving two round trips over `run_atomic_in` (`min_connections > 0` pools verify via `acquire()` first to avoid SQLx's 300 s detached maintenance task on idle refusal, still saving one round trip). Pre-callback opening failures return `PgAtomicError::Begin`; replaceable idle session, fatal termination or transport failures log a redacted warning under `batter_sqlx::pool` and retry once via `acquire()` within one `acquire_timeout` (losing queue position; idle opening timeouts log and return `PoolTimedOut`, non-session errors such as read-only recovery `0A000` or `25006` fail fast, and SQLx's `before_acquire` / slow-acquire logs do not run on the idle fast path). Once the callback runs, commit, rollback and uncertainty outcomes match `run_atomic_in`. Use it where a workflow calls `scope.application` once.

**Changed:** on verified PostgreSQL 18.6–18.x, 19.1+ and 20.0+ releases, `batter_sqlx` `PgProfiledPool` release resets and `PgSessionProfile::reset_and_apply` (also via `batter::sqlx`) no longer run `DISCARD PLANS`, so statements inside PL/pgSQL and SQL routines keep their plans when a profiled connection is reused. Upgrading PostgreSQL across 18.6 activates plan retention automatically with no code change. Older servers, PostgreSQL 19.0 (which shares SQLx's `190000` startup version with `19beta*`), prereleases, hardened `DISCARD ALL` fallbacks, initial pool connections, and retiring raw-`PgPool` runners still discard plans (before 18.6 PostgreSQL kept applying row-level security policies after role membership, attribute, or database ownership changes — CVE-2026-14666). Client and server prepared statements are still cleared by default. Read [Plans kept between checkouts](crates/batter-sqlx/README.md#plans-kept-between-checkouts) before you upgrade.

**Breaking:** `batter_sqlx::verification::UnsupportedSurface` and
`RequiredSurface` (also via `batter::sqlx::verification`) gain
`RowLevelSecurity`. Every completed authority report now lists it in
`VerificationReport::unsupported()`, because authority verification never reads
row-level security enablement, `FORCE` or policies. Verdicts are unchanged unless
a policy adds `RequiredSurface::RowLevelSecurity` to `required_surfaces`, which
makes an otherwise clean report `Incomplete` (reports with findings remain
`Violations`). Add the variant to exhaustive matches and to any exact
`unsupported()` comparison, and check row-level security separately where tenant
isolation depends on it.

**Breaking:** `batter_at_rest::Keyring::new` (also via `batter::at_rest`) now
requires an explicit `FormatPolicy` argument (`FormatPolicy::V2Only` for new
stores; `MigrateReadV2SealV1`, then `MigrateReadV1SealV2`, then `V2Only` when
migrating live version-1 records) so existing deployments cannot silently cut
over to v2-only. Format version 2 uses CNSA 2.0 primitives (AES-256-GCM,
HKDF-SHA384, 32-byte per-wrap random salt, 32-byte CMT-4 key commitment) and
raises `MAX_ENVELOPE_BYTES` from `256` to `384`. `FORMAT_VERSION` was replaced
by `FormatVersion`, `FORMAT_VERSION_V1`, and `FORMAT_VERSION_V2`;
`ContentDescriptor::format_version` now returns `FormatVersion`,
`ContentDescriptor::encode` now returns `Vec<u8>`, `Envelope::from_parts` /
`Envelope::with_wrapped_key` now return `Result<Envelope, Error>`, and the
exhaustive `Error` enum adds `VersionMismatch`, `LegacyFormatDisabled`, and
`LegacyFormatRequiresReseal`. See [batter-at-rest README](crates/batter-at-rest/README.md)
and [format-v2.md](crates/batter-at-rest/docs/format-v2.md).

**Added:** `batter_at_rest::MacKeySha384` (`MAC_SHA384_BYTES = 48`),
`batter_at_rest::MacKeySha512` (`MAC_SHA512_BYTES = 64`), `WRAPPING_SALT_BYTES`,
`KEY_COMMITMENT_BYTES`, `Keyring::format_policy`, and `WrappedKey::format_version`,
re-exported under `batter::at_rest`.

**Breaking:** `batter_sqlx::verification::PolicyError` (also via `batter::sqlx::verification`) adds `PolicyError::AuthorityInputs { limit, count }`, returned (inside `ManifestError::Policy` for exact-role manifests) when authority inputs exceed the limit; it displays as "authority policy has {count} inputs, over its capacity of {limit}" with the diagnostic code `sqlx.verification_policy_authority_inputs`. `PolicyError::AuthorityCapacity` now covers only the 32-entry allowance lists and the 10,000-row migration and schema-inspection lists. Update an exhaustive `match` on `PolicyError` (including one reached through `ManifestError::Policy`) by adding a `PolicyError::AuthorityInputs { limit, count }` arm; code that matched `AuthorityCapacity` and alerts or telemetry keyed on `sqlx.verification_policy_authority_capacity` for oversized policies or manifests should update to `AuthorityInputs { .. }` / `sqlx.verification_policy_authority_inputs`. `count - limit` is the excess observed at the rejecting stage (exact for policy validation and generated-policy preflight, `1` when bounded iteration stops early at `limit + 1`, and declaration or expansion counts for earlier manifest preflights, which can differ from the normalized policy's count). One limit now governs both exact-role manifests and authority policies, raised from 10,000 to 20,000 inputs (superseded by the 200,000-input and portioned-catalog entry above).

**Breaking:** `PgLease::migrate_and_apply` and its variants (also via
`batter::sqlx`) refuse with `managed::ManagedApplyError::AbandonedObjects { identities }`
when the ledger records an object that still exists (matched by exact canonical
identity) but the manifest neither declares nor retires it, and with
`ManagedReleaseError::InvalidLedger` if an undeclared ledger row has an invalid
kind or identity. Previously apply deleted that ledger row and left the routine
or trigger live, and `verify_managed_objects` then reported `WithinDeclaredPolicy`.
Add a `Retirement` to drop an object (only if no other manifest manages it,
including when rolling back to a manifest missing newer entries), or guard a
ledger-row delete with `to_regclass(...) IS NOT NULL` in a forward migration to
keep an object unmanaged or move it to another ledger without breaking fresh
installs. Objects a migration already dropped need neither; retire an object
before renaming or moving it across schemas/types (`ALTER ... RENAME`/`SET SCHEMA`).
Add `AbandonedObjects` to exhaustive matches.

**Breaking:** `batter_runlimit::RunResult` (also via `batter::runlimit::RunResult`) moves bounded storage-capacity exhaustion out of `RunResult::Rejected` into `RunResult::StorageCapacity { index, batch_size, retry_after }` (which prevents factory invocation even under `QuotaMode::Shadow`) and narrows `RunResult::Rejected.denial` from `Denial` to `QuotaDenial`. Map `RunResult::Rejected` to HTTP `429` (`denial.retry_after()`) and `RunResult::StorageCapacity` to HTTP `503` (with optional `retry_after`), and audit any wildcard `matches!(..., RunResult::Rejected { .. })` checks; `RunResult`'s `Debug` implementation now redacts `T`, `E`, and `B` payloads without requiring `Debug` bounds. Likewise, `batter_runlimit::attempts::AttemptError` (also via `batter::runlimit::attempts::AttemptError`) narrows `AttemptError::Denied` from `AttemptDenial` to `LeaseDenial` (`Busy` / `Backoff`) and moves capacity exhaustion into `AttemptError::StorageCapacity`. Upstream `runlimit_core::Denial` and `runlimit_core::attempts::AttemptDenial` are unchanged.

**Added:** `batter_sqlx::PgProfiledPool` (also via `batter::sqlx`) now provides inherent profile-preserving atomic methods (`run_atomic`, `run_atomic_in`, `run_atomic_with`, `run_atomic_with_in`, `run_atomic_fail_fast_with`, and `run_atomic_fail_fast_with_in`), mirroring the `&PgProfiledPool` free runners without repeating fresh-connection resets. `PgSessionProfile` adds `for_connect_options` (snapshotting `options.get_username()` as `login_role`) and `with_application_name`, and both `with_application_name` and `with_setting("application_name", ...)` now enforce PostgreSQL's printable-ASCII, 63-byte round-trip limit at construction.

**Breaking:** `batter_core::lifecycle::Supervisor::start_unapproved` (also via `batter::lifecycle`) now returns `Result<UnapprovedSupervisor, EmptySupervisorError>` when no components or process capacity are registered (`EmptySupervisorError` implements `RedactedDiagnostic` with `"shutdown.empty_supervisor"` and exposes `into_supervisor()` / `into_cleanup()` to recover pending finalizers; `Supervisor::is_empty()` is now public). Propagate with `?` after registering a component or process capacity, or use `ShutdownHandle::new_with_readiness_approval()` for standalone readiness; `Supervisor::start` and `Startup` continue reporting `ShutdownCause::EmptySupervisor` after cleanup.

**Changed:** The Runlimit decision and attempt outcome types exposed under
`batter::runlimit::native` and `batter::runlimit::postgres` are `#[must_use]`,
so ignoring a denial after `?` is a compiler warning. See
[the Runlimit changelog](runlimit/CHANGELOG.md).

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
