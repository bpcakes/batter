# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

**Breaking:** `batter_sqlx::verification::PolicyError` (also via `batter::sqlx::verification`) adds `PolicyError::AuthorityInputs { limit, count }`, returned (inside `ManifestError::Policy` for exact-role manifests) when authority inputs exceed the limit; it displays as "authority policy has {count} inputs, over its capacity of {limit}" with the diagnostic code `sqlx.verification_policy_authority_inputs`. `PolicyError::AuthorityCapacity` now covers only the 32-entry allowance lists and the 10,000-row migration and schema-inspection lists. Update an exhaustive `match` on `PolicyError` (including one reached through `ManifestError::Policy`) by adding a `PolicyError::AuthorityInputs { limit, count }` arm; code that matched `AuthorityCapacity` and alerts or telemetry keyed on `sqlx.verification_policy_authority_capacity` for oversized policies or manifests should update to `AuthorityInputs { .. }` / `sqlx.verification_policy_authority_inputs`. `count - limit` is the excess observed at the rejecting stage (exact for policy validation and generated-policy preflight, `1` when bounded iteration stops early at `limit + 1`, and declaration or expansion counts for earlier manifest preflights, which can differ from the normalized policy's count). One limit now governs both exact-role manifests and authority policies, raised from 10,000 to 20,000 inputs: on the measured routine-heavy exact-role workload, compile and verification scale linearly here and stay well below the ~55,000-input point where verification's separate 10,000-row per-query catalog bound refuses that shape, though catalog-row-heavy shapes (such as many relation ACLs, columns, or zero-argument `PUBLIC` routines) can still hit `VerificationError::CatalogCapacity` even after compiling.

**Breaking:** `batter_runlimit::RunResult` (also via `batter::runlimit::RunResult`) moves bounded storage-capacity exhaustion out of `RunResult::Rejected` into `RunResult::StorageCapacity { index, batch_size, retry_after }` (which prevents factory invocation even under `QuotaMode::Shadow`) and narrows `RunResult::Rejected.denial` from `Denial` to `QuotaDenial`. Map `RunResult::Rejected` to HTTP `429` (`denial.retry_after()`) and `RunResult::StorageCapacity` to HTTP `503` (with optional `retry_after`), and audit any wildcard `matches!(..., RunResult::Rejected { .. })` checks; `RunResult`'s `Debug` implementation now redacts `T`, `E`, and `B` payloads without requiring `Debug` bounds. Likewise, `batter_runlimit::attempts::AttemptError` (also via `batter::runlimit::attempts::AttemptError`) narrows `AttemptError::Denied` from `AttemptDenial` to `LeaseDenial` (`Busy` / `Backoff`) and moves capacity exhaustion into `AttemptError::StorageCapacity`. Upstream `runlimit_core::Denial` and `runlimit_core::attempts::AttemptDenial` are unchanged.

**Added:** `batter_sqlx::PgProfiledPool` (also via `batter::sqlx`) now provides inherent profile-preserving atomic methods (`run_atomic`, `run_atomic_in`, `run_atomic_with`, `run_atomic_with_in`, `run_atomic_fail_fast_with`, and `run_atomic_fail_fast_with_in`), mirroring the `&PgProfiledPool` free runners without repeating fresh-connection resets. `PgSessionProfile` adds `for_connect_options` (snapshotting `options.get_username()` as `login_role`) and `with_application_name`, and both `with_application_name` and `with_setting("application_name", ...)` now enforce PostgreSQL's printable-ASCII, 63-byte round-trip limit at construction.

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

**Added:** `PgAtomicTransaction::operation_until_or_interrupt` retains a
rejection and the signal in `PgOperationError::RecoveryInterrupted` when a
signal interrupts savepoint recovery. Flags writes expose the rejection
and interrupted cleanup through `RollbackFailure`.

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

- Breaking: writers now check the original stored row with the publication
  decoder, exposed as `batter_flags_core::low_level::decode_state`. A nested
  object that previously decoded as a string now gives
  `WriteOutcome::Refused(Refusal::UnknownRowEncoding)`, even for a no-op.
  This applies to `write` (including explicit values), `archive`, `restore`,
  `submit` and `submit_with_interrupt`. The CLI exits 3 with
  `nothing written: this writer cannot decode the stored row`. Inspect the
  row with a writer that understands its encoding. For producers of v1 rows,
  use the scalar form for both active and archived state.

  | Operation | Before | After |
  | --- | --- | --- |
  | `set`, flag `archive` or `restore` | `{"encoding":1,"variant":{"$serde_json::private::RawValue":"\"on\""}}` | `{"encoding":1,"variant":"on"}` |
  | `kill`, switch `archive` or `restore` | `{"encoding":1,"switch":{"$serde_json::private::RawValue":"\"engaged\""}}` | `{"encoding":1,"switch":"engaged"}` |

  Strict writes also consider both possible states of an unreadable
  governor. A previously accepted flag change may return `invariant_unmet`
  or `invariants_unjudged` (exit 3). Before treating a successful call to
  `store.submit(request, policy, deadline, receiver).await?` or
  `store.submit_with_interrupt(request, policy, deadline, &mut interrupt).await?`
  as an acknowledgement, inspect its outcome.

  ```rust
  // Before
  let outcome = store.submit(request, policy, deadline, receiver).await?;
  // After, also for the result of submit_with_interrupt
  match store.submit(request, policy, deadline, receiver).await? {
      WriteOutcome::Refused(reason) => review_refusal(reason),
      other => report(other),
  }
  ```

- Breaking: `SnapshotDirectory::open` now requires read access to the
  directory as well as write and search access. The writer needs a readable
  directory descriptor to lock. A write/search-only directory fails startup
  with `DirectoryError::Missing` and displays
  `the last-good directory does not exist or cannot be read`.
  Grant the service account read access before restarting.

  ```rust
  // Before, with a service-owned directory at mode 0300
  let directory = SnapshotDirectory::open(path)?;
  // After, with the same permissions
  assert_eq!(SnapshotDirectory::open(path.clone()).unwrap_err(), DirectoryError::Missing);
  // After granting read access, for example with mode 0700
  let directory = SnapshotDirectory::open(path)?;
  ```

- Breaking: a last-good file version above `i64::MAX` cannot be reported
  to PostgreSQL. `register_in` now rejects that file and uses the configured
  startup policy. A malformed file displays `the last-good file is malformed`.
  Discard the unusable cache and let the next valid publication replace it.

  ```rust
  // Before, with file version 2^63
  assert_eq!(flags.startup_file(), StartupFile::Published { version: Version::new(1_u64 << 63) });
  // After, with the same file
  assert_eq!(flags.startup_file(), StartupFile::Unusable(FileProblem::Malformed));
  ```

- Listings and audit images preserve JSONB text as a string when decoding
  could change a number, a reserved object member or a deeply nested image.
  Handle that representation before accessing object fields. Rollout
  messages now describe confirmations at or above the requested version.
  The existing JSON keys remain available.

- Breaking: `Base::record_view` now rejects another base's unpublished
  record, including after a refused read or rejected file restore. Use the
  publisher registered with the intended base. A mismatch returns
  `ViewError::ForeignSnapshot` and displays `the snapshot was validated for another base`.

  ```rust
  // Before
  let view = base.record_view(other_publisher.record(), policy, recent)?;
  // After
  let view = base.record_view(base_publisher.record(), policy, recent)?;
  ```

- Breaking: before upgrading processes, regenerate and apply the
  `FlagsRole::ServingProcess` grants. Existing roles running
  `store.prune(limit, deadline).await`, standalone writers and standalone
  catalog readers need one more process column.
  Presence-only roles running `presence.heartbeat(&report, deadline).await`
  or `presence.heartbeat_observed(snapshot, &held, &floor, deadline).await`
  need the schema check. Without the additional read the operation can
  return `flags store failed (Database)` with SQLSTATE `42501`.
  For hand-written grants, keep all other privileges and update these reads.

  | Operation | Before | After |
  | --- | --- | --- |
  | `PresencePrune` | `SELECT (expires_at, manifest_digest, process_id, retention_seconds) ON flags.flag_processes` | `SELECT (expires_at, last_seen_at, manifest_digest, process_id, retention_seconds) ON flags.flag_processes` |
  | `AuditedWrite` | `SELECT (build, expires_at, manifest_digest, process_id, row_encoding, snapshot_source, snapshot_version, stopped_at) ON flags.flag_processes` | `SELECT (build, expires_at, last_seen_at, manifest_digest, process_id, row_encoding, snapshot_source, snapshot_version, stopped_at) ON flags.flag_processes` |
  | `CatalogRead` | `SELECT (manifest_digest) ON flags.flag_processes` | `SELECT (last_seen_at, manifest_digest) ON flags.flag_processes` |
  | `Presence` | No control table read | `SELECT (singleton, schema_revision) ON flags.flag_control` |

  The combined serving role already reads the two control columns.
  `FlagsRole::OperatorCli` already reads the full process table. Each
  prune retains the latest heartbeat when deleting process rows. Listings
  and first writes without a running declarer use the latest heartbeat
  across both remaining rows and retained catalogs to choose a declaration.
  A registered heartbeat on an older schema records a skip even before the
  first refresh completes.

- Breaking: a signal while awaiting rollback of a no-op or refusal now
  returns `flags store failed (Interrupted)`. Code that previously received
  a successful decision after the signal should handle interruption for
  either call shape. For `submit`, change
  `let outcome = store.submit(request, policy, deadline, receiver).await?;`
  to `let result = store.submit(request, policy, deadline, receiver).await;`.
  For a shared interrupt, change
  `let outcome = store.submit_with_interrupt(request, policy, deadline, &mut interrupt).await?;`
  to `let result = store.submit_with_interrupt(request, policy, deadline, &mut interrupt).await;`.
  Handle either result the same way.

  ```rust
  match result {
      Err(error) if error.class() == ErrorClass::Interrupted => interrupted(),
      other => report(other?),
  }
  ```

  The CLI reports `interrupted before COMMIT; nothing written` with exit 1.
  Once COMMIT is submitted the command still waits for settlement. The
  command deadline and signals also cover Unix account lookup. A timeout
  there reports `the timeout passed while preparing the connection`.

- Operator warnings now describe possible switch overrides and leave rollout
  unconfirmed when no process is Live. The JSON keys and write IDs are unchanged.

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
