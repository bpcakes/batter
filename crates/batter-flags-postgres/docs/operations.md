# Flags control plane operations (experimental)

## Migrate before deploying

Run `PooledStore::migrate` as a finite command under a login that is neither the
serving nor the operator login, before the build that needs it serves. When a
loader sees an older schema it reports `LatestRead::SchemaBehind`, which
blocks `Gate::Published` even with a usable last-good file. Heartbeats on the
older schema count toward `RegisteredFlags::presence().skipped`.

The heartbeat checks its own transaction's schema even before the loader has
a verdict. After migration it can report `not_loaded` or `persisted_file` on
a compatible database while a separate snapshot read is failing. A failed
read leaves the previous schema verdict in place for readiness.

Schema revision 2 assigns an immutable identity to each audit event. Apply the
migration first, then apply the updated serving, audited-write, catalog-read and fleet-read grants before
upgrading processes or the CLI. Reapply the serving grant fragment before
deploying the updated pruner. It reads `flags.flag_processes.last_seen_at`
to keep catalogs for 30 days after the final heartbeat. Grant that read
to standalone writers and catalog readers too, so both can rank declarations
across prune batches. The combined operator role already has it. A presence-only
role needs `SELECT (singleton, schema_revision) ON flags.flag_control`.
Upgrade every process that prunes. An older pruner can still discard a
heartbeat more recent than the daily sample. Once that process row is gone,
the exact time cannot be recovered from the catalog.
During a rolling upgrade, the new fleet reader
lists a Live process with a version-only heartbeat under `behind` until it
reports an accepted primary read with its event identity.

## Engage a kill switch

```sh
guard=$(batter-flags --output json show outbound_halt | jq -er .data.revision_guard) || exit 1
batter-flags kill outbound_halt engage --actor ops --reason "contain failures" --if-revision "$guard"
batter-flags fleet --write VERSION/UUID         # data.write_id from the write report
```

Exit 0 means the command succeeded, not that it wrote: read the report's
`outcome` (`written`, `written_undeclared` or `unchanged`). Exit 3 is a
precondition failure with nothing written. Exit 4 means the outcome is unknown.
Use the report's `data.proposed_write_id` with `batter-flags fleet --write VERSION/UUID`
to check for that exact event. Inspect `batter-flags history outbound_halt`
and the current revision before deciding whether a new write is appropriate.
`fleet --write VERSION/UUID` also exits 0 while the rollout is pending or
no process is Live. A true `data.rollout.reached` means every Live process
reports a confirmed publication in this history at or above the requested
version. On a pending rollout, `data.rollout.applied` counts those reports.
A process can skip the requested version entirely. With no Live processes
the fleet cannot confirm application.
Processes poll for writes. Even after a successful refresh a process may
hold a flag or override it with a switch. During a rolling upgrade, builds
that declare both keys can disagree about whether the switch governs the
flag. Check the relationship in each build before interpreting an override
warning. Before reading the rollout, allow
the longer of the poll interval and the refresh run budget, plus one more run
budget (derived from the serial schedule; no test measures it). The settings floor
(`FLAG_OUTBOUND_HALT=engaged` and a restart) engages the switch without the
store. Releasing a switch, even one the store already holds released, warns
with the number of Live processes whose settings floor keeps it engaged, counting only processes whose catalog declares the
switch; a process whose floor sample overflowed without listing it is counted
in a separate warning, as possibly engaged. If a signal interrupts this read,
the report retains the write outcome and warns that the count is unavailable.

## Change flags an invariant relates

A strict `set` or flag `restore` exits 3 with `refusal` `invariant_unmet`
if a flag could become newly held or the written flag could remain held.
Nothing is written. `data.unmet` lists those holds and their invariants.
Continuing holds on other flags are omitted from both this list and an
accepted write's `data.deferral.unmet`. A successful strict write can leave
an earlier hold on another flag in place.

If a dependency's governing switch is
unreadable, the writer considers both switch states. A process that retained
Released can meet an invariant that would fail under Engaged.
If an earlier hold substituted a code default for either input, the next
judgement reports `basis = "code_default"`. Check that input's own
prerequisites even when both stored values look compatible.
Write the missing flag first. For a `both_or_none` pair or two flags that
require each other, pass `--accept-invariant-hold` on
the first write, read the warning naming the possible hold, then write the other
without it.

`invariants_unjudged` counts catalogs of Live or Silent declarers under
`data.catalogs`. The writer could not decode the manifest for
`data.undecodable` catalogs. In each of the `data.held_governors` remaining
unjudged catalogs, more than four governing switches have stored rows the
writer cannot decode against their declarations. Even a current encoding can
have a mismatched shape. A process may still be serving an earlier snapshot.
Inspect the declaring builds, stored rows and process reports before accepting
the risk. An accepted write reports the same counts under
`data.deferral.unjudged`. A `kill` or switch `restore` reports possible new
holds. Neither holds nor unjudged catalogs refuse the change. The revision,
encoding and coordinated-flip checks still apply. `archive` skips the
invariant and coordinated-flip checks.

## Restore or fail over the flags database

The restored database can lack writes that processes have already seen.
Check the restored state before making another change. A write advances one
past the higher of the head and the highest eligible Live `control_plane`
report visible in its transaction. The first write may see zero, some or all
of the new heartbeats. It cannot recover lost writes.

Each running reader compares a valid read with its own last control-plane
publication. The version alone cannot tell you what happened.

| Read | Reader action |
| --- | --- |
| Lower version | Refuse with `Regressed` and retain the prior publication. |
| Equal version, matching snapshot digest | Confirm the rows. The next heartbeat can report the restored history's audit identity, even if it changed. |
| Equal version, different snapshot digest | Refuse with `DigestDrift` and retain the prior publication. |
| Higher version | Apply the snapshot and judge its rows against the local catalog. |

The digest covers the version and row contents, excluding the audit UUID.
Refusals do not renew freshness. A restarted process can publish a usable
last-good file and accept the first valid control-plane read even if its
version is lower than the file's. Processes may temporarily disagree.

1. Inspect `batter-flags history KEY` and `batter-flags show KEY`. Pass
   any relevant write ID to `batter-flags fleet --write VERSION/UUID`.
   `write_absent` means this history lacks that exact event, even if a
   different write now has the same version.
2. Allow time for a successful refresh and a heartbeat. Use `batter-flags
   fleet` to check `last_seen_at`, source and version against the expected
   processes. Restored process rows can contain old reports. Check loader
   refusals and the rollout again. If readers have confirmed the intended
   state, no recovery write is needed.
3. If readers are still ahead or report drift, plan a restart or an intended
   audited change after the fresh reports arrive. For `kill` or `set`, use
   `--if-revision` with the current `data.revision_guard` from `show`. A
   report at least 1,000,000 (`MAX_VERSION_JUMP`) above the head is excluded
   from the bump. Plan a restart for readers that far ahead.
4. An `unchanged` result creates no event and moves no version. Check any
   new `data.write_id` with `fleet --write VERSION/UUID` after refresh and
   heartbeat. Verify the served decisions separately.

## Size the pool

Each process holds up to three flags sessions at once (refresh, heartbeat,
prune) on top of the application's peak. Exhaustion presents as `Stale` and
applies each switch's stale rule.

## Version the environment with the build

A process's settings floor, its environment class and its catalog travel with
its build: change them by deploying, and expect `batter-flags fleet --write`
to group Live processes by build, snapshot source, reported version and declared revision.
