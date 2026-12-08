# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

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

**Breaking:** The SQLx adapter's atomic outcomes separate a `COMMIT` the runner
never submitted (`PgAtomicError::CommitNotSubmitted`) from an unconfirmed one,
and some outcomes that were `Uncertain` now arrive as `CommitNotSubmitted`.
Profile drift a body makes inside an operation is found by the next check, not
by that operation. The replacement items carry the before/after migration:
[runner outcomes](crates/batter-sqlx/src/atomic_runner/outcome.rs),
[failure policies](crates/batter-sqlx/src/atomic_policy.rs), and the
[low-level commit](crates/batter-sqlx/src/atomic/error.rs).
