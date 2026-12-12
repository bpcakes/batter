# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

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

## Experimental typed flags

**Added:** [Declared flags and kill switches](crates/batter-flags/README.md),
an optional audited PostgreSQL control plane, protected HTTP, job and periodic
gates, and the [operator command](crates/batter-flags-cli/README.md).
See [ADR-017](docs/adr/017-typed-flags-control-plane.md) and the
[rollout example](crates/batter/examples/rollout.rs).

**Breaking:** `HttpFailure` gains `Disabled`. In an exhaustive match, replace
the final `HttpFailure::Internal => internal(),` with that arm followed by
`HttpFailure::Disabled => disabled(),`. For a wildcard match, replace
`_ => unavailable(),` with `HttpFailure::Disabled => disabled(), _ => unavailable(),`.
The default response is 503 with code `disabled`. Completion events report
`gate_outcome="disabled"` or `gate_outcome="unmatched_view"` for a missing
or wrong-typed gate view.

**Breaking:** `register_skippable_in` records skipped periodic invocations
separately. A skip cannot acknowledge startup. Exhaustive `PeriodicSummary`
patterns and literals need the new `skipped` field.

  ```rust,ignore
  // Before:
  let PeriodicSummary { invocations, succeeded, recoverable_failures, deadline_exceeded,
      stop_interrupted, unsampled_failures, saturated, first_failure, last_failure,
      terminal_failure, acknowledged, completion } = summary;
  // After: name `skipped`, or end the pattern in `..`.
  let PeriodicSummary { invocations, succeeded, skipped, .. } = summary;
  ```

**Added:** `PgAtomicTransaction::commit_until` checks the deadline before
COMMIT submission and distinguishes a missed acknowledgement. Replace
the earlier experimental `tx.commit_unless(interrupt)` and `PgCommitStop`
with `tx.commit_until(deadline, interrupt)` and `PgCommitError`.

**Breaking:** The SQLx 0.9.1 migration policy also covers bounded migrations.
Replace `lease.migrate_until(&no_tx_bundle, limits, deadline).await?` with
`lease.migrate_until(&transactional_bundle, limits, deadline).await?` after
making the forward migrations transactional. Existing migration files must
stay immutable. A bundle requiring driver replay needs explicit authorization
through [the low-level migration API](crates/batter-sqlx/src/low_level.rs),
which leaves timeout management to the caller. The bounded refusal displays
`PostgreSQL bounded operation failed` and retains `NonTransactionalMigration`
as the configuration cause.

### Upgrading earlier flags builds

- Breaking: guarded flags writes now require the identity of an observed
  audit event. Replace `Precondition::UnchangedSince(version)` with
  `Precondition::UnchangedSince(listing.revision)` after reading the key.
  For an absent row, replace `UnchangedSince(Version::new(0))` with
  `UnchangedSince(RevisionGuard::Initial)`. Read the display counter with
  `listing.revision.version().get()` in place of `listing.revision.get()`.
  Add `Refusal::RevisionHistoryMismatch` to exhaustive refusal matches.
  Already-satisfied requests still return `Unchanged`.

- Breaking: for a positive revision, replace CLI argument
  `--if-revision "$revision"` (from `data.revision`) with
  `--if-revision "$guard"` (from `data.revision_guard` in `show` or `list`).
  The absent-row argument remains `--if-revision 0`. A bare positive counter
  exits 2 with `--if-revision requires 0 or VERSION/UUID from the revision_guard field of show`.
  A guard naming a missing event exits 3 with `data.refusal = "revision_history_mismatch"`.
  Before running `list` or `show` under an existing catalog-read login,
  apply the updated grant fragment. An old grant can return SQLSTATE
  `42501` until the login has `SELECT (version, publication_id) ON flags.flag_audit`.

- Breaking: a first last-good write can replace the inherited cache at a
  lower version while the destination is still the file observed at startup.
  Previously, opening on version 7 and later publishing version 2 could
  replace a concurrent writer's version 8. The same sequence now keeps 8.
  When the destination cannot be read, the pending write reports
  `LastGoodStatus::Waiting` with `PersistFailure::Io` and retries.

- Breaking: `WriteOutcome::Uncertain` carries the proposed audit identity.
  Replace `Uncertain { proposed_version, .. } => proposed_version` with
  `Uncertain { proposed_write_id, .. } => proposed_write_id.version()`.
  For reconciliation, compare the full `proposed_write_id` with the retained
  audit event. A deprecated counter field could disagree with that identity,
  so the Rust type omits it. CLI JSON derives its existing `proposed_version`
  from the new `proposed_write_id` field.

- Add `batter_flags_postgres::WriteInterrupt` and
  `PooledStore::submit_with_interrupt`. One interrupt can span a command's
  reads, write preparation and settlement: a request is retained once seen,
  and a dropped sender disables it for every later wait. `submit` keeps its
  one-shot receiver and wraps it. The `batter-flags` command uses it so a
  signal during COMMIT still stops the follow-up fleet read (`batter-jkw6.64`).

- Breaking: rollout confirmation uses the write ID returned by an acknowledged
  write. A restored history can omit or reuse a numeric version.
  Replace `fleet.rollout(version)` with
  `store.rollout(write_id, deadline).await?.1`, and
  `batter-flags fleet --version 8` with `batter-flags fleet --write 8/UUID`
  using the complete `data.write_id` from the write or history report.
  An exhaustive `match rollout { Reached { .. } => …, Pending { .. } => …, NoLiveProcess => … }`
  now includes `WriteAbsent => …`. A version-only compatibility shim could
  confirm a different write after a restore, so it is omitted.
  Replace `Written { version, .. } => version` with
  `Written { write_id, .. } => write_id.version()`, and
  `WrittenUndeclared { version, .. } => version` with
  `WrittenUndeclared { write_id, .. } => write_id.version()`.
  Replace `entry.version` with `entry.write_id.version()` for history rows.
  A duplicate public counter could disagree with the ID, so these field
  changes have no deprecated shim. Reapply the audited-write grants to allow
  the writer to read the identity of its trigger-created audit row.

- Flags schema revision 2 identifies each audit event across restores. Migrate
  and apply the updated serving and fleet-read grants before upgrading. The
  fleet reader keeps older version-only heartbeats pending. Registered flags
  operations use the pool’s effective role after reset, and unreadable rows
  are isolated during write-side invariant checks.
