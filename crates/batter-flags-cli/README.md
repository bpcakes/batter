# batter-flags-cli

The `batter-flags` operator command for the flags control plane. The package
is not published; build it from the repository:

```sh
cargo run -p batter-flags-cli -- --help
```

Experimental. The command reads `BATTER_FLAGS_DATABASE_URL`, captured once,
and refuses to run while any ambient `PG*` variable is set. The URL is parsed
natively and built through setters without a password file: a host off the
loopback interface requires `sslmode=verify-full` (the default, optionally
with an absolute `sslrootcert`), while `disable` and `require` are accepted
only on loopback. The tables live in the fixed `flags` schema. No diagnostic
renders the URL, the connection options or a database message; failures name
a SQLSTATE at most.

| Command | Does |
| --- | --- |
| `list [--expired \| --orphaned \| --declared-only]` | every stored or declared key, with its numeric `revision` and its `revision_guard` |
| `show <key>` | one key; an absent key has revision 0 and guard `"0"`, and a key neither stored nor declared reports `kind` and `value_type` as `null` |
| `set <key> <variant>` | sets a release or mode flag |
| `kill <switch> engage\|release` | engages or releases a kill switch |
| `archive <key>`, `restore <key>` | archives or restores a key |
| `history <key> [--after V]` | the key's newest page of audited events in one bounded read, with a warning when older events are retained; `--after V` reads the page after version V instead (`0` starts from the first event) and warns with the next `--after` when more follow; each event carries `recorded_at`, the database's time of the write |
| `fleet [--write VERSION/UUID \| --flag KEY]` | the fleet, a rollout check, or a key's declarers |

Pass the `revision_guard` string from `show` or `list` to `--if-revision`.
An absent key has guard `0`. A stored key has guard `VERSION/UUID`, naming the
audit event that last changed it. A changing write requires that event in
the current history and the key’s revision at or below the watermark. A
missing or replaced event within the current head returns exit 3 with
`data.refusal = "revision_history_mismatch"`. Read the key again and inspect
the restored value before considering a new write. An already satisfied
request returns `unchanged` even with a stale guard.

Scripts that used the numeric `.data.revision` from `show` must read
`.data.revision_guard`. A bare positive number now exits 2 before connecting.

```sh
guard=$(batter-flags --output json show outbound_halt | jq -er '.data.revision_guard')
batter-flags kill outbound_halt engage --if-revision "$guard" --actor ops --reason "contain failures"
```

Writes require `--actor`, `--reason` and exactly one of `--if-revision GUARD` or
`--yes`; every argument is validated before the command connects. `set` and
`kill` write only keys a retained catalog declares. `archive` and `restore`
also act on a key no retained catalog declares any more, because archiving a
key whose declarations were all pruned is the cleanup archive exists for. A
flip a retained catalog marks coordinated, by `set`, `kill` or `restore`, is
refused, inside the write's own transaction, unless `--accept-rolling-flip` is
given, because processes apply it poll by poll. A flag write after which processes of a running declarer
would newly hold a flag for an unmet `requires`, `conflicts` or
`both_or_none` invariant is refused the same way (`invariant_unmet`, each held
flag and its invariant under `data.unmet`), and so is one a running
declarer's catalog from a newer build cannot be judged for
(`invariants_unjudged`), unless `--accept-invariant-hold` is given. The
judgement replays the processes' own over the stored rows, the write applied,
and the code defaults (`basis`); it cannot see a process's settings or
staleness, and each process judges again when it loads. Change a
`both_or_none` pair, or two flags that require each other, with the hold
accepted on the first write. Kill switches are never refused for what
engaging one holds. A write reports each accepted hold, each engaged kill
switch governing the written flag and each unjudged catalog under
`data.deferral` and as a warning. `data.deferral.flip` is `rolling` or
`coordinated`; a coordinated flip written with `--accept-rolling-flip` also
warns that processes apply the write poll by poll, not together. Releasing a kill switch, even one
already released (`unchanged`), warns with the number of Live declarers whose
settings floor keeps it engaged, and separately with the number whose floor
sample overflowed without listing it, which may.
`invariants_unjudged` names each cause apart (`data.undecodable`,
`data.held_governors`) and suggests an upgrade only for the first. `fleet
--write VERSION/UUID` groups Live processes by build, `snapshot_source`,
`snapshot_version` and declared revision, so a version restored from the
last-good file never merges with one the control plane applied.

Copy `data.write_id` from the write or history report. A missing or replaced audit event yields `data.rollout.write_absent = true` and `reached = false`.

There is one end-to-end `--timeout` (1 to 60 s) and no operation is ever
retried. The pool holds at most one connection at a time, but each store
operation retires its connection when it ends, so a command that reads before
it writes opens one connection per operation, and connection establishment
follows SQLx's own retry within the timeout. Every command first refuses a
standby and a schema older than it requires. SIGINT or SIGTERM during that
check or a standalone read ends the command at once with `interrupted` (exit 1). During a
write, a signal before COMMIT is sent, including during the continuity check
just before it, rolls the write back; once COMMIT is sent the signal waits and
the real outcome is reported. On release, a signal that arrives during COMMIT or during the subsequent fleet read returns the settled write report with a warning that the settings floor count was unavailable.

After the command settles and closes its pool, runtime shutdown does not wait
for blocking work. A stalled hostname lookup therefore cannot delay delivery
of that report or process exit. This does not prove the lookup stopped before
exit. An unwinding command also releases the runtime before resuming its panic;
it claims no settlement and produces no ordinary report. The ordinary unit
suite exercises panic exit and deadline, SIGINT and SIGTERM settlement
with a blocked task on the command's runtime, inside an external Unix watchdog;
it does not stall the operating system's resolver itself.

Exit codes: 0 ok, 1 failed with nothing written (a database rejection of
COMMIT included), 2 usage, 3 precondition not met (a revision mismatch, every
store refusal, a coordinated flip and an unmet invariant), 4 commit outcome unknown (check `data.proposed_write_id` using `batter-flags fleet --write VERSION/UUID` and inspect history before considering a new write with `--if-revision`), 101 panic. Under
`--output json` every exit writes exactly one JSON document, except the
argument parser's own exits (a usage error, `--help` and `--version`) and a
panic. The document has `command`, `exit`, `outcome`,
`message`, and optionally `data` and `warnings`; renaming any of them is a
breaking change.

The ignored live suite runs against a disposable PostgreSQL 18 server:

```sh
BATTER_FLAGS_POSTGRES_TEST_DATABASE_URL=postgres://... \
  cargo test -p batter-flags-cli --test live -- --include-ignored --test-threads=1
```

See [flags operations](../batter-flags-postgres/docs/operations.md) for deployment order, guarded changes and recovery after a restore.
