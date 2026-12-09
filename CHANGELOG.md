# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

**Breaking:** `batter_at_rest::Keyring::new` (also via `batter::at_rest`) now
defaults to `FormatPolicy::V2Only`: sealing uses CNSA 2.0 format version 2
(AES-256-GCM, HKDF-SHA384, 32-byte per-wrap random salt, 32-byte CMT-4 key
commitment) and opening or rewrapping legacy version-1 envelopes fails with
`Error::LegacyFormatDisabled`. Existing deployments with persisted version-1
records must use `Keyring::new_with_policy` (`MigrateReadV2SealV1`, then
`MigrateReadV1SealV2`, then `V2Only`) and allow `MAX_ENVELOPE_BYTES` (raised
from `256` to `384`). `FORMAT_VERSION` was replaced by `FormatVersion`,
`FORMAT_VERSION_V1`, and `FORMAT_VERSION_V2`; `ContentDescriptor::format_version`
now returns `FormatVersion`, `ContentDescriptor::encode` now returns `Vec<u8>`,
and `Envelope::from_parts` / `Envelope::with_wrapped_key` now return
`Result<Envelope, Error>`. See [batter-at-rest README](crates/batter-at-rest/README.md)
and [format-v2.md](crates/batter-at-rest/docs/format-v2.md).

**Added:** `batter_at_rest::MacKeySha384` (`MAC_SHA384_BYTES = 48`) and
`batter_at_rest::MacKeySha512` (`MAC_SHA512_BYTES = 64`), re-exported under
`batter::at_rest`, for CNSA 2.0-aligned HMAC-SHA384 and HMAC-SHA512 identities.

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
