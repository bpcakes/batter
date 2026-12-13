# References: Typed flags control plane

[Architecture decisions](../adr/README.md) · [Flags adapter](../../crates/batter-flags/README.md)

These source checks support the flags packages of
[ADR-017](../adr/017-typed-flags-control-plane.md). Each record names the
version and date actually inspected; it is not a new dependency audit.
Re-check the resolved dependency before changing an integration.

## Command shutdown and inherited HTTP records, 2026-11-12

`batter-jkw6.58` rechecked the installed sources selected by `Cargo.lock`.
SQLx 0.9.0 `sqlx-core/src/net/socket/mod.rs:192` passes the host and port to
Tokio's TCP connector. Tokio 1.54.1 `src/net/addr.rs:219` resolves a non-numeric
host through `spawn_blocking`; `src/runtime/runtime.rs:39-50` records that
runtime Drop waits indefinitely for blocking work, while
`shutdown_background` (`:494-495`) uses a zero shutdown timeout. The command
therefore releases its runtime explicitly after settlement. This is a check of
the pinned primary source, not an executed stalled-DNS experiment.

`http` 1.5.0 `src/extensions.rs:34` derives `Clone` for `Extensions`, and
`:296-320` clones the stored values through its private type-erased trait.
Private record types consequently remain copyable through the whole map.
Axum group entry must clear inherited records; making an extractor non-Clone
alone cannot enforce request-local policy.

Axum 0.8.9 `src/routing/url_params.rs:6-46` keeps private URL parameters and
appends them during nested routing; `src/extract/matched_path.rs:91-143` keeps
private nested-path state and concatenates an earlier matched path. Its public
`RawPathParams` extractor (`src/extract/path/mod.rs:503-524`) observes but does
not remove the private parameters. `http` 1.5.0 exposes typed extension removal
and whole-map clearing, with no public dynamic filter. These pinned-source
checks explain the separately tracked whole-map routing limit (`batter-oj37`),
not a supported native reset mechanism.

## Flags control plane, 2026-11-08

`batter-jkw6.26` records the external semantics the flags packages of
[ADR-017](../adr/017-typed-flags-control-plane.md) rely on. The pages below were
fetched on 2026-11-08 unless marked otherwise; package facts were read from the
sources Cargo.lock resolves.

SQLx 0.9.0 (`sqlx-postgres/src/options/`):
`PgConnectOptions::new_without_pgpass` reads the libpq environment defaults (`PGPORT`, `PGHOSTADDR`, `PGHOST`, `PGUSER` and others,
`options/mod.rs:56-68`), and URL parsing starts from it (`options/parse.rs:9-10`),
so options a root builds from a URL still carry those defaults.

`rustls-native-certs` 0.8.4 reads `SSL_CERT_FILE` and `SSL_CERT_DIR`
(`src/lib.rs:200-205`, `:363-364`). This and the SQLx defaults are the
dependency environment reads ADR-017 lists; no other dependency was audited.

File replacement: POSIX.1-2017
[`rename`](https://pubs.opengroup.org/onlinepubs/9699919799/functions/rename.html)
(Issue 7, 2018 edition) keeps "a link named *new*" visible "throughout the
renaming operation" when *new* exists, its rationale requires the action to be
atomic, and a rename that fails other than with `EIO` leaves *new* unaffected;
`EXDEV` covers links between file systems. Linux man-pages 6.19
[`fsync(2)`](https://man7.org/linux/man-pages/man2/fsync.2.html): fsync of a
file "does not necessarily ensure that the entry in the directory containing
the file has also reached disk"; that needs "an explicit fsync() on a file
descriptor for the directory". The last-good file therefore writes a
temporary file under the directory lock, syncs it, renames it over the final
name within the one directory and syncs the directory. Recorded from the plan
and not re-fetched: Rust 1.98.1 `File::sync_all` issues `F_FULLFSYNC` on Apple
targets and `fsync` elsewhere. On macOS 27.2 arm64 (APFS) a directory's
`File::sync_all` returned `Ok` in a probe on 2026-11-08 (`batter-jkw6.28`);
power-loss durability and `flock` on tmpfs or overlayfs remain unverified.

The flags adapter uses rustix 1.1.5
[`openat`](https://docs.rs/rustix/1.1.5/rustix/fs/fn.openat.html),
[`unlinkat`](https://docs.rs/rustix/1.1.5/rustix/fs/fn.unlinkat.html) and
[`renameat`](https://docs.rs/rustix/1.1.5/rustix/fs/fn.renameat.html)
with single-component relative names. Linux
[`openat(2)`](https://man7.org/linux/man-pages/man2/open.2.html)
describes the directory descriptor's stable reference across renames.
[`unlinkat(2)`](https://man7.org/linux/man-pages/man2/unlink.2.html)
uses that descriptor for removal and
[`renameat(2)`](https://man7.org/linux/man-pages/man2/rename.2.html)
takes a descriptor for each name. Both names in a snapshot replacement
use the same locked directory.

OpenTelemetry semantic conventions v1.45.0
([`feature-flags-events.md`](https://github.com/open-telemetry/semantic-conventions/blob/v1.45.0/docs/feature-flags/feature-flags-events.md)):
the evaluation event is named `feature_flag.evaluation` and is a release
candidate in a document marked Development; `feature_flag.key` is required,
`feature_flag.result.variant` is conditionally required when a variant exists,
`feature_flag.result.value` is opt-in then, and the well-known
`feature_flag.result.reason` values are `cached`, `default`, `disabled`,
`error`, `split`, `stale`, `static`, `targeting_match` and `unknown`. Batter's
`Reason` has six of them, `static`, `default`, `disabled`, `cached`, `stale`
and `error`; it has no `targeting_match` or `split`, since per-subject
rollouts left the epic, and no `unknown`.

Recorded from the plan's research and not re-fetched: PostgreSQL 18
documents `nextval` as never rolled back, so a sequence can leave gaps and, with
a cache above one, hand out values out of order across sessions; the store
instead bumps one counter row under its row lock inside every writing
transaction, which the concurrent-write tests of `batter-flags-postgres`
exercise. On Unix `std::env::set_var` is sound only in a single-threaded
program while `cargo test` runs tests as threads of one process, which is why
flags tests inject a `SettingsSource` or clear a child process's environment.

## Flags store primary-source recheck (T-12, 2026-11-06)

The installed SQLx 0.9.0 `Migrator::run_direct` calls `Migrate::lock` before
schema/history work; PostgreSQL's implementation executes `pg_advisory_lock`
outside migration transactions and starts a transaction per ordinary migration.
PostgreSQL 18 [SET](https://www.postgresql.org/docs/18/sql-set.html) limits LOCAL
settings to the current transaction and says they have no effect outside one.
The [client timeout settings](https://www.postgresql.org/docs/18/runtime-config-client.html)
distinguish statement, lock-wait and idle-in-transaction limits. The new native
bounded migration path uses session settings for these phases and retires the
session so they cannot leak into pool reuse. This is based on installed source
and the versioned primary docs, rechecked during the T-12 review repair.

Installed SQLx 0.9.0 `sqlx-core/src/migrate/migrator.rs` provides
`dangerous_set_table_name` and `create_schema`; the flags migrator fixes its own
ledger at `flags._sqlx_migrations`. The workspace's `batter-sqlx` atomic owner
retires on completion and wraps both validation and COMMIT failures in
`CommitUnconfirmed`; its read-only owner begins REPEATABLE READ READ ONLY and
retires after rollback. T-12 composes these installed APIs rather than the stale
plan's plain-SQLx owner.

The version-counter/poller tests exercise the store's inference from lock
retention through commit.
[CREATE TRIGGER](https://www.postgresql.org/docs/18/sql-createtrigger.html)
defines deferred constraint triggers and TRUNCATE statement triggers.
[CREATE FUNCTION](https://www.postgresql.org/docs/18/sql-createfunction.html)
documents SECURITY DEFINER search-path protection and revoking PUBLIC execution.
The migration fixes the definer search path, schema-qualifies relation lookup,
and revokes PUBLIC execute in the same transaction. Live tests use a fresh
non-superuser writer login, not owner privilege, for enforcement claims.


## PostgreSQL 18 schema search path, 2026-11-08

PostgreSQL 18 [§5.10.3](https://www.postgresql.org/docs/18/ddl-schemas.html#DDL-SCHEMAS-PATH),
fetched on 2026-11-08: the default `search_path` is `"$user", public`, whose
first element names "a schema with the same name as the current user" and is
ignored when no such schema exists; "the first schema in the search path that
exists is the default location for creating new objects". For a role named
`flags`, the flags schema therefore shadows `public` once it exists. The first
hosted `native-flags-postgres` run, whose admin role was named `flags`, failed
this way, and a local run under a temporary role named `flags` reproduced it
and showed a host migrator that ignores missing versions writing into the
flags schema and ledger unrefused by `PooledStore::migrate`
(`batter-jkw6.34`). The store's own statements are schema-qualified.

PostgreSQL 18 [Table 9.71](https://www.postgresql.org/docs/18/functions-info.html),
fetched on 2026-11-08: `current_schemas` "returns an array of the names of all
schemas presently in the effective search path", omitting items "that do not
correspond to existing, searchable schemas". The refusal in
`PooledStore::migrate` (`batter-jkw6.34`) relies on both facts. Batter's
read-only snapshot hardens its own path with `SET LOCAL search_path =
pg_catalog, pg_temp` after `DISCARD ALL`, so the check sets the session default
from `pg_settings.reset_val` for one fully qualified statement and restores the
hardened path. A local run under a temporary role named `flags` (dropped after)
was refused on the first migration, after it ran, and on the second, before.

## Flags command and pruning, 2026-12-12

The locked `sqlx-postgres` 0.9.1 implementation of
`PgConnectOptions::new_without_pgpass` in `src/options/mod.rs` calls
`whoami::username` without `PGUSER`. The Unix implementation in `whoami`
2.1.3 (`src/os/unix.rs`) calls `getpwuid_r` synchronously. The command
offloads construction alone. Tokio 1.54.1 documents that
[`shutdown_background`](https://docs.rs/tokio/1.54.1/tokio/runtime/struct.Runtime.html#method.shutdown_background)
can return while a blocking task continues.

PostgreSQL 18 documents [per-table locking and skipping locked rows](https://www.postgresql.org/docs/18/sql-select.html#SQL-FOR-UPDATE-SHARE)
and [row lock compatibility](https://www.postgresql.org/docs/18/explicit-locking.html#LOCKING-ROWS).
Pruning locks due processes for deletion and takes `FOR NO KEY UPDATE` on
their catalogs, compatible with the heartbeat's key-share read. The
[data-modifying CTE](https://www.postgresql.org/docs/18/queries-with.html#QUERIES-WITH-MODIFYING)
updates the catalog once per batch from the same locked rows the delete uses.
PostgreSQL 18 [`GREATEST`](https://www.postgresql.org/docs/18/functions-conditional.html#FUNCTIONS-GREATEST-LEAST)
ignores a null argument. The declaration queries therefore retain a catalog's
recorded time when the last process row disappears and the maximum remaining
heartbeat is null.
PostgreSQL 18 [unique index checks](https://www.postgresql.org/docs/18/index-unique-checks.html)
wait for an uncommitted deletion and then check again. A
[`SELECT FOR UPDATE` at READ COMMITTED](https://www.postgresql.org/docs/18/transaction-iso.html#XACT-READ-COMMITTED)
can wait for that deletion before the insert computes its timestamps. The
live presence test holds the deletion across a full liveness interval and
checks the renewed times against the database clock.

The locked `sqlx-core` 0.9.1 `src/migrate/migrator.rs` checks missing versions
in `validate_applied_migrations` and compares known checksums separately in
`run_direct`. The flags migrator accepts newer ledger entries and still
rejects a known version with a different checksum.

PostgreSQL 18 [JSON input and output](https://www.postgresql.org/docs/18/datatype-json.html#JSON-INPUT-OUTPUT)
describes the normalized text of a `jsonb` value. The locked `sqlx-postgres`
0.9.1 decoder in `src/types/json.rs` calls `serde_json::from_slice`.
`serde_json` 1.0.154 applies a nesting limit in `src/de.rs`. The live
operator tests store a payload nested 150 levels deep. Listings and audit
pages preserve the database text for images the decoder rejects.

The pinned `sqlx-core` 0.9.1 enables `serde_json`'s `raw_value` feature.
In `serde_json` 1.0.154, `src/value/de.rs` interprets a reserved member as
an embedded JSON value, and `src/de.rs` can parse oversized integers through
`f64`. Both conversions can succeed while changing a stored image. Live
tests bind JSON text directly in PostgreSQL and check a nested object in a
scalar field and the integer `18446744073709551617`. The store uses the
publication grammar for writes and preserves the original JSONB text when
operator inspection cannot guarantee an exact representation.
