# batter-flags-postgres

Experimental PostgreSQL 18 flags store. `PooledStore` owns each acquisition,
transaction, timeout and connection disposition through `batter-sqlx`. It
stores audited writes, catalogs, process presence and the fleet view; it does not
publish snapshots or register process tasks, which `batter-flags` owns.

```rust
use batter_flags_core::{FlagKey, SwitchState};
use batter_flags_postgres::{Actor, Change, ChangeReason, ExplicitValue,
    PooledStore, Precondition, RevisionGuard, StoreTiming, Write, WriteOutcome};
use std::time::Duration;
use tokio::time::Instant;

# async fn example(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
let timing = StoreTiming::new(Duration::from_secs(2), Duration::from_secs(3),
    Duration::from_secs(1), Duration::from_secs(3))?;
let store = PooledStore::new(pool, timing);
store.migrate(Instant::now() + Duration::from_secs(30)).await?;
let change = Change::new(Actor::new("operator")?,
    ChangeReason::new("contain outbound failures")?,
    Precondition::UnchangedSince(RevisionGuard::Initial));
let request = Write::explicit(FlagKey::new("outbound_halt")?,
    ExplicitValue::Switch(SwitchState::Engaged), change);
match store.write(request, Instant::now() + Duration::from_secs(3)).await? {
    WriteOutcome::Written { .. } | WriteOutcome::WrittenUndeclared { .. } => {},
    WriteOutcome::Unchanged { .. } => {},
    WriteOutcome::RevisionMismatch { .. } => {},
    WriteOutcome::Refused(_) => {},
    WriteOutcome::Uncertain { .. } => { /* reconcile before another write */ },
}
# Ok(()) }
```

Use `Write::set` and `Write::kill` for retained declarations. `Write::explicit`
requires a compatible kind/value/state arm and may create a never-declared key;
it still applies environment, archive, encoding, CAS and fleet checks. This is
an application capability, not operator-CLI authority. Actors and reasons are
validated text, not authentication; the audit separately records `session_user`.
Archive/restore take `Archive::new(key, change)`; archives load as absent.

`load` returns an opaque `Loaded` read at one REPEATABLE READ READ ONLY primary
snapshot. `loaded.candidate(&validation_scope)` passes all rows to the existing
core validator. Higher/extra-field encodings remain present so core can hold them.
A standby returns `ErrorClass::Standby` without a candidate. `history` returns
a `HistoryPage` of at most `HISTORY_PAGE` (1000) rows strictly after a version,
in counter order, with `next: Continuation` saying whether more follow; a keyed
read has its own statement over the keyed index. `recent_history(&key)` returns
a key's newest page in one read, with `earlier: Earlier` saying whether older
events are retained. To reconcile a proposed identity directly, pass it to
`rollout`. `keys`, `key`, `history`, `recent_history` and the fleet reads refuse a standby and an unusable schema in
their own snapshot. A `ProcessPresence` heartbeats and stops only through the
store that issued it. Only explicit fields expose actor, reason and row images. Default diagnostics do not print them.

Listings and history read each state and audit image separately.
`StoredState::value()` returns an object for a decoded image. For decimals,
integers outside the `i64` and `u64` ranges, decoder-reserved markers or
images beyond the decoder's limits it returns the complete PostgreSQL JSONB
text as a string. An absent before-image remains `None`.
The row's presence, revision guard, write ID and history position survive
either representation. Writes and invariant checks use the same
[`low_level::decode_state`](../batter-flags-core/src/encoding.rs) on the
original row text as publication. An unreadable target is refused even for
a no-op. A governor with an unreadable row can retain either switch state.

## Presence, prune and the fleet view (T-13)

A `ProcessPresence` holds what does not change between heartbeats: a process id
minted for it, its application, environment and build labels, its catalog as a
`CatalogPublication`, the revisions it resolved and its `Cadence` (liveness and
retention, whole seconds from 1 s to 24 h). It is made from the store that
heartbeats it (`ProcessPresence::new(&store, ...)`), and
`presence.heartbeat(&report, deadline)` runs one READ COMMITTED transaction.
It checks the schema revision before using the publication column and locks
any previous process row. If a prune is deleting that row, renewal waits for
the deletion to settle before sampling the server clock, even when it must
insert the row again. It takes a key-share lock on the stored catalog and inserts the catalog and its entries
only when none is stored. Heartbeats refresh the catalog's reference at most
once a day and upsert the process row with a
server-clock expiry and the row's own cadence. A heartbeat never clears a stop;
`presence.stop(deadline)` consumes the presence, records the stop and leaves the
expiry alone. Neither is audited or retried, so
an unknown commit is `ErrorClass::CommitUnknown` and the next heartbeat restates
presence.

`prune(PruneLimit, deadline)` deletes, with `FOR UPDATE SKIP LOCKED`, process rows
whose expiry is older than the server clock minus their own retention. Each
batch preserves the latest `last_seen_at` of the rows it removes when that
heartbeat is newer than the catalog's daily sample. Catalog deletion requires
both 30 days since the last heartbeat and no remaining process rows. A heartbeat
waiting on a prune's lock publishes its catalog again once the delete commits.

`fleet` and `fleet_declaring(&key)` read every process row (or every declarer of
a key) with the head in one read-only snapshot, each as `ProcessState::{Live,
Silent, Stopped}`. `PooledStore::rollout(write_id, deadline)` checks the requested audit event in that same snapshot and returns `WriteAbsent` if it was lost or replaced. For each Live process, its control-plane counter must fall between the requested
version and the current head, and its publication identity must match the
immutable event at that counter in this database. A reader can skip the target
version and confirm a later publication. A version reused after a
restore can describe a different write. Version-only reports, including those
from older processes, remain pending. `heartbeat_observed` accepts the
`Publication` from an accepted primary read through `HeartbeatSnapshot::Published`.
The registered loader handles that handoff.

## Ordering and failure contract (T-12)

One counter row serializes first writes and updates. The store locks and bumps it,
reads the row and catalogs, checks (in order) stored encoding, requested kind,
archive status, unchanged state, CAS, environment restrictions, declaration and
live/silent decodability, then changes one row. Refusals and
no-ops roll back the bump. `UnchangedSince(guard)` takes the revision returned
by `key` or `keys`. An absent key has guard `0`. A nonzero guard is
`VERSION/UUID` and must name a retained audit event in the current history.
This prevents a change authorized before a restore from overwriting a
different event that later reused its counter. The key's latest version must
be at or below that watermark. An already satisfied request remains unchanged
even with an old guard. The committed audit's `unchanged_since:N` text
keeps its original format, with N identifying the checked event in that history.
Logins holding `CatalogRead` need SELECT on `flag_audit(version, publication_id)`.

Live means not stopped and not expired by the server clock. Silent means expired
but not stopped/pruned. Every row is classified at one server instant that
precedes the snapshot it is read from: a fleet read uses its transaction's
start, before its first statement takes the REPEATABLE READ snapshot, and a
write reads its key's declarations, declarers and their catalogs in one
statement at that statement's `statement_timestamp()`. A heartbeat renewed
after the snapshot therefore never makes a continuously Live process read
Silent, and a build published mid-write is judged by every check or none.
Live and Silent declarers block incompatible writes and archive. A recorded
stop or pruning the row clears that process's block. Expiry plus retention
only makes a row eligible for pruning. Only Live
counts for `Written`. With no Live declarer, a Silent or Stopped declarer
yields `NoLiveDeclarer`. If only unreferenced catalogs declare the key, the
basis is `Orphaned`. `NeverDeclared` means no retained catalog declares the
key at the time of the mutation. It also covers archiving or restoring a
row after pruning its last declaration. A changing `Write::set` or
`Write::kill` still requires a retained declaration even for an existing row.

For an unstored key, listings take the kind and value type of the declaring
catalog with the latest heartbeat, breaking ties by manifest digest. First
writes prefer a Live or Silent declarer and otherwise use that same ordering.
Both queries compare each catalog's recorded timestamp with the latest
heartbeat still in its process rows. Pruning a batch preserves that order.

The bump takes the counter to one above the larger of the head and the highest
version any Live process reports from the control plane; a persisted-file or
not-loaded heartbeat does not count, and neither does a report at or beyond
`MAX_VERSION_JUMP` (1,000,000) above the head, which is the widest step the
counter guard accepts from any writer. After a restore the write may see only
some of the current heartbeats. Each reader compares the result with its own
last control-plane publication. A lower version is `Regressed`, a higher one
applies and an equal one confirms the current history only if its row digest
matches. A different digest gives `DigestDrift`. Lost writes stay lost.

Check history, fresh heartbeats and `fleet --write VERSION/UUID` before
making another change. A reader that already confirmed the restored state
needs no additional write. See the
[recovery procedure](docs/operations.md#restore-or-fail-over-the-flags-database)
for readers still ahead or reporting drift.

The writer compares holds before and after each change for each catalog,
process kind and combination of retained switch states. `Deferral.unmet`
and `Refusal::InvariantUnmet` list possible new holds and a continuing hold
on the written flag. Both omit continuing holds on other flags. `Deferral`
also reports possible overrides and counts unjudged catalogs.

For an unreadable governing switch, the
writer checks both states a process could retain. If more than four
governing switches in a catalog have rows the writer cannot decode, the
writer leaves that catalog unjudged. A process may still be serving a
snapshot from before those writes. `overridden_by` combines possible overrides
from the judged catalogs. Builds can disagree about which switch governs a
flag, and some or all processes may have retained a released state. The same
uncertainty applies to `unmet` when an invariant depends on a governed flag.
The writer records the basis at each judgement. If an earlier hold substituted
a code default for either flag, the later basis is `CodeDefault` even when
both stored rows exist.

For a flag write or restore, `WritePolicy::STRICT` refuses those holds and
unjudged catalogs. Changing or restoring a switch can report new holds
without triggering either refusal. For both flags and switches, strict
policy refuses a flip that a retained catalog marks `Coordinated`. Archive
skips both checks.

The counter and audit versions follow commit order. They have no allocation gaps
except the one a write after such a restore leaves below itself.
Triggers reject unaudited writes, stale/future row versions, a counter that does
not increase,
unpaired counter advances at COMMIT, state deletion, audit mutation and table
truncation. Trigger functions are SECURITY DEFINER with a fixed safe search path,
qualified table resolution and no PUBLIC execute grant. Their errors are static.
Readers poll the current state and can skip intermediate writes. The application's
declared settings floor remains the outage containment mechanism.

`Uncertain` retains native `batter-sqlx::CommitUnconfirmed` or a commit-phase
deadline, with the complete proposed audit identity (`proposed_write_id`).
A later write with the same version, actor and reason has a different ID.
SQLSTATE ErrorResponses rejecting COMMIT
(such as P0001) are certain errors; connection-loss/unknown-completion and
shutdown codes remain uncertain. There is no replay. Before COMMIT is invoked,
deadline/drop retires the connection and cannot commit this library's private
body; local retirement is not acknowledgement of server-session termination.

`PooledStore::submit` and `submit_with_interrupt` accept an interrupt that
ends the write with `ErrorClass::Interrupted` until COMMIT is sent and never
after. This includes the wait for rollback of a no-op, refusal or failed
preparation. An interrupt retires the connection without claiming rollback
acknowledgement. `RollbackFailure` retains both a preparation error and an
interrupted cleanup, including an interruption during savepoint recovery.
`submit_with_interrupt` borrows a `WriteInterrupt`, so one signal can
also stop the command's later reads: a request is retained once seen, and a
dropped sender disables every later wait. `submit` wraps a one-shot receiver.

While the write holds the counter lock, invariant replay yields between
catalogs and between the before and after judgments for each process kind.
Interrupts and deadlines are cooperative. Parsing one manifest and running
one judgment are synchronous, so neither has a hard latency bound.

The current Batter atomic/snapshot owners retire even after acknowledged success
or rollback. This store retains that policy instead of adding a second pooling
protocol. The native COMMIT owner checks the absolute deadline immediately before
submission, after continuity validation. Expiry before submission is a definite
deadline failure. A deadline during acknowledgement leaves the outcome uncertain.
The snapshot owner
also has no separately bounded acquisition seam, so load/history and migration
preflight are wholly capped by the acquire limit as well as the caller deadline.
Writes cap acquisition/setup separately and bound all subsequent work by the
caller deadline. Server statement, lock and idle-in-transaction settings are
transaction-local and capped by the remaining budget for store transactions.
Migration uses `PgLease::migrate_until`: native SQLx locks outside a transaction
and starts its own migration transactions, so the owner installs session limits
that inherit into those transactions and retires even on success. Migration
scripts are trusted and can override settings; migration interruption does not
prove that no migration committed. No caller coordinates pooling or cleanup.

`operation_until` and `inspect_until` keep an observed application rejection
outside the bounded native recovery future. If cleanup times out, the store
retains that rejection plus `ErrorClass::Deadline` through `RollbackFailure`;
it does not replace an observed SQLSTATE with a cause-free timeout. External
cancellation of the whole store future still discards its result. Request kinds,
row/archive and process presence states, and prepared commit/rollback decisions
are explicit internal enums. Only consuming native completion proofs turn a
prepared decision into an acknowledged public outcome.

## Schema and authority

The initial migration and its SQLx ledger live in **`flags`**, independent of the
host's `_sqlx_migrations`. No existing migration is edited. `MIGRATOR` is the
strict, low-level bundle; `PooledStore::migrate` tolerates newer flags migrations
while validating known checksums. The migration SQL for vendoring is
`CREATE_FLAGS_SQL`, `INDEX_AUDIT_BY_FLAG_SQL` and `PUBLICATION_IDENTITY_SQL`,
in order. The third migration raises `REQUIRED_SCHEMA_REVISION` to 2 and adds
the audit and presence identity columns. Reapply the affected grants after
migration. Migration checksums use SQLx’s SHA-384.
Queries always qualify the flags schema; changing `search_path` cannot redirect
writes. Rows are unscoped; environment is a heartbeat label.

The reverse direction is the application's: PostgreSQL's default `search_path`
is `"$user", public`, so for a role named `flags` the `flags` schema comes first
once it exists. The host's unqualified names then resolve into it, SQLx's
default `_sqlx_migrations` ledger included, and unqualified `CREATE TABLE`
places tables there. A strict host migrator then fails with `VersionMissing`.
One with `set_ignore_missing(true)` records its versions in the flags ledger
and creates its tables in `flags` without error, and `PooledStore::migrate`,
which also ignores versions it does not know, never refuses them; only the
strict `MIGRATOR` does. `PooledStore::migrate` therefore refuses with
`ErrorClass::SearchPath` when a session of its pool would resolve into
`flags` (`batter-jkw6.34`), before anything is migrated (`batter-jkw6.41`).
PostgreSQL resolves that session's default path, which `DISCARD ALL` restores,
and its `current_schemas` lists only existing schemas, so the probe creates the
schema if it is absent inside a transaction it always rolls back: a refused
first migration creates and applies nothing. The probe needs only the database
`CREATE` privilege that SQLx's own `CREATE SCHEMA IF NOT EXISTS` needs on every
run. A server or search-path refusal applies nothing; a failure while
migrating can follow committed migrations, and a rerun applies nothing twice.
The probe and the migration use separate connections: those of one
pool share their defaults unless the login's role or database settings or the
pool's connect options (`PgPool::set_connect_options`) changed while it held
connections. Sessions of other pools or logins, including a separate host
migration login, stay the application's to configure: do not name such a role
`flags`, or give it an explicit `search_path` without `flags`. The strict
`MIGRATOR` does not check.

The migrator owns tables and functions. Serving writer logins must be non-owner,
non-superuser and unable to set `session_replication_role`. They need schema
USAGE, SELECT on control/state/catalog/entry/process tables, UPDATE(version) on
control and INSERT/UPDATE on state. Writers also need
`SELECT (version, publication_id) ON flags.flag_audit` to validate revision
guards and return the new write ID. History readers need broader SELECT on
audit. Every operator read first reads control's `schema_revision` (with
`singleton`) for its guard; `batter_flags::grants` lists each operation's exact
privileges. They receive **no** INSERT/UPDATE/DELETE on audit, no schema CREATE, and
no ownership membership. Database owners/superusers/replica-mode sessions are
outside the guard claims. Schema creation does not grant application roles;
fixture setup does, and the later adapter grants inventory owns production
selection. No new process-registration API is introduced here.

Before upgrading an existing serving login, reapply the serving grant fragment.
Pruning, audited writes and catalog reads need
`SELECT (last_seen_at) ON flags.flag_processes`. The combined CLI role
already reads this column for fleet reports. A standalone
presence login also needs `SELECT (singleton, schema_revision) ON flags.flag_control`,
which the registered loader already has.

## Verification

```sh
cargo test -p batter-flags-postgres --locked
# Explicitly provide a disposable PostgreSQL 18 administrative endpoint:
cargo test -p batter-flags-postgres --locked -- --ignored --test-threads=1
```

The second command requires `BATTER_FLAGS_POSTGRES_TEST_DATABASE_URL`. It uses
the repository-pinned external `postgres-test-harness` to create and clean up
isolated databases. Docker provisioning stays outside this library. The wire
proxy test suppresses an actual successful COMMIT acknowledgement; the
commit-refusal test injects an ErrorResponse at COMMIT through a deferred trigger. Standby and older-server checks use injected server values;
no actual replica or PostgreSQL 17 server is claimed. The standby refusal of
`load`, `preflight` and the operator reads (`keys`, `key`, `history` and the
fleet reads) goes through one store check, which a test-only hook makes read
as a standby: the ignored live unit test
`every_read_and_the_load_refuse_a_standby_before_reading_anything` asserts
`Standby` from each of them on an unmigrated store, before any schema or row
is read. The read-only snapshot pins `search_path` to `pg_catalog, pg_temp`, so
no session can stand in for a replica, and no suite runs one: a real replica's
`pg_is_in_recovery()` stays unverified. Shared core encoding
vectors, schema column lists and the initial migration checksum are pinned.
