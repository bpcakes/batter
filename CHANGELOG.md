# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

**Added:** Exhaustive `ShutdownOutcome` (`wait_outcome`, `shutdown_outcome`,
`classify_shutdown`, `SharedShutdownReport::classify`,
`ServiceOutcome::shutdown_outcome`) distinguishes clean stops after earlier
callback interruptions from failed stops, while
`batter_runledger::low_level::register_in_assuming_owned_callbacks` (backed by
`runledger_runtime::low_level::classify_assuming_owned_callbacks`) lets an
application root explicitly authorize dependency cleanup when its callbacks
spawn no detached work (`batter-32o6`). See
[outcome.rs](crates/batter-core/src/lifecycle/outcome.rs) and
[low_level.rs](crates/batter-runledger/src/low_level.rs).

**Breaking:** `ManagedSettlement` replaced `is_success` and
`allows_dependency_cleanup` with `disposition() -> ManagedDisposition` and
`into_diagnostic()`; `batter_runledger::NativeReport` no longer implements
`ManagedSettlement` or exposes unreconciled disposition checks; `ShutdownReport`
is `#[non_exhaustive]`; `DriverOutcome` and `ShutdownFailure::Coordinator` wrap
`CoordinatorFailure`; `abort_deadline()` returns `Option<AbortDeadline>` with
`AbortDeadline::changed` replacing `abort_deadline_before`; and
`runledger_runtime` moved enclosing stop forwarding onto
`low_level::request_shutdown_since` with `PreparedSupervisor::start_with_enclosing_clock`
returning `(Supervisor, EnclosingSupervisorShutdown)` plus new
`RuntimeShutdownFailure` variants (`EvictedStopInterruptions`,
`UnsampledInterruptions`). See the `Migration:` notes in
[managed.rs](crates/batter-core/src/lifecycle/managed.rs),
[report.rs](crates/batter-core/src/lifecycle/report.rs),
[driver.rs](crates/batter-core/src/lifecycle/driver.rs),
[stop_clock.rs](crates/batter-core/src/lifecycle/capability/stop_clock.rs),
[lib.rs](crates/batter-runledger/src/lib.rs), and
[failure.rs](runledger/runledger-runtime/src/settlement/report/failure.rs).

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
