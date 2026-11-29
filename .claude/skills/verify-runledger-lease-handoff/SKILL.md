---
name: verify-runledger-lease-handoff
description: "Model-check (TLA+) and row-shape-test (live PostgreSQL 18) the runledger-postgres expired-lease handoff between claim, worker and reaper. Use before and after any change to job lease claim, heartbeat, mark-running, completion, unstarted-claim release, reaper batch/deferral/ordering, or lease decoding (runledger/runledger-postgres/src/jobs/queue/{claim.rs,claim_ids.sql,release.rs,reaper.rs,reaper/batch.rs,failure_transition.rs,attempts.rs,lifecycle/*}, src/jobs/rows/lease.rs, runledger-runtime/src/reaper/cadence.rs), and when a review finding concerns lease fencing, reaper progress, attempt budgets or persisted lease values."
---

# Verify the Runledger lease handoff

Two checks guard one protocol: who may write a `job_queue` row while its lease is live, after it expires, and after the reaper defers or releases it.

- **Model** (`runledger/runledger-postgres/verification/lease_handoff/`): `LeaseHandoff.tla` explores every interleaving of claim, worker statements, the clock and reaper passes, within small bounds.
- **Row-shape harness** (`runledger/runledger-postgres/tests/lease_row_shapes.rs`): runs the real entry points on persisted values that a non-library writer can leave behind.

The model cannot see value domains, and the harness cannot see interleavings. Run both.

## What is promised

| Property | Rule | Harm when broken |
|---|---|---|
| `ExpiredWorkerFenced` | Once a worker's lease has expired, or its claim was replaced, no statement that worker sends under that claim changes the row. | A stale task heartbeats, starts, releases or settles a job that the reaper or another claim now owns: duplicate execution, or a lost retry schedule. |
| `NoSilentSkip` | An expired lease is never hidden by the reaper's batch filter for more than N passes without being reaped or reported as a deferred-row error. | The job stays `LEASED` with nothing in diagnostics, and its execution-resource claim stays reserved. |
| `EventualReap` | With a batch of one, a lease that decodes is reaped within N passes of expiring, even beside a row the decoder rejects on every pass. | One malformed row starves healthy expired leases. |
| `AttemptBudget` | A claim never leases an attempt beyond `max_attempts`. | A job runs past its attempt budget. |
| Row-shape oracle | Every entry point, given any persisted value class, either moves the row to a state that decodes, or leaves it unchanged and reports it. A healthy row in the same batch still progresses. | Panics, batch-wide rollbacks, or rows that are silently skipped forever. |

N is the number of rows in the scenario. The Nth pass that leaves a healthy expired row waiting breaks `EventualReap`. A row that becomes decodable through deferral starts counting healthy passes on the following pass. For `NoSilentSkip`, each report resets the count of hidden passes. When a deferred row moves behind every row that is already due, each other row can take a batch of one at most once before a given row.

## Run

```sh
runledger/runledger-postgres/verification/lease_handoff/check.sh                    # every config, about 10 s
runledger/runledger-postgres/verification/lease_handoff/check.sh current_fencing    # one config
cargo test -p runledger-postgres --test lease_row_shapes -- --ignored --nocapture   # harness; needs Docker
```

`check.sh` installs pinned Java (`java@temurin-25`) and TLC 1.7.4 through mise, and checks the jar's SHA-256. The first run needs the network. You can set `TLA2TOOLS` and `JAVA` to skip mise.

It runs every config in `expected.tsv` and compares the outcome: `pass`, or `violates:<Invariant>@<last step>#<states in TLC's shortest counterexample>`. It exits 0 only when every config matches, and it prints the directory that holds each config's TLC output (`<config>.out`).

The step and the length both matter. A new, shorter path to an already-known violation changes them, so it shows up as `UNEXPECTED` instead of hiding behind the known finding.

The harness, about 5 s on a warm build, passes only when its set of violating cells equals `runledger/runledger-postgres/tests/lease_row_shapes/known_violations.txt`. Otherwise it prints two lists, `BASELINE NEW` and `BASELINE FIXED`, and fails.

For both checks, a pass means "no new findings". It does not mean "no findings".

Read every counterexample, and any passing run you want to explain, with the pstack `/statechart` skill. It turns a TLC result into the shortest path in plain words and a state chart. Refer to it by name; its commands change between releases.

## Known findings at the sync commit

Each `current_*` config is the code at the sync commit. A `current_*` config that violates is a known finding. It is recorded in `expected.tsv`, not hidden.

| Config | Finding | Counterexample in the code's terms |
|---|---|---|
| `current_fencing`, `isolated_failure_settlement` | Handler failure can settle an expired lease | The worker locks and checks a live lease. While it holds the lock the clock reaches expiry. Both the retry and dead-letter UPDATEs still match and can commit. |
| `isolated_release` | Round-3 #4: worker unstarted release is not fenced at mutation time | 1. `claim_prestart_jobs`. 2. The clock reaches `lease_expires_at`. 3. The same worker calls `release_unstarted_job_claim`; `release.rs:159-198` has no `lease_expires_at > clock_timestamp()`, so it resets the row to `PENDING`. No reaper deferral is needed. |
| `current_reaper_progress` | Round-3 #1: reaper starvation | 1. An older expired row fails decode and is deferred via `next_run_at` (`reaper.rs:236-246`). 2. With `reaper_interval >= reaper_retry_delay_ms`, it is due again on the next pass. 3. It wins `ORDER BY lease_expires_at` (`reaper.rs:111`) every time. 4. The younger healthy lease is never reaped. |
| `current_reaper_progress_late_pass` | Round-3 #1, under a weaker condition | The same starvation with interval < retry delay, when one pass starts late (a pass takes time). What matters is the gap between pass starts, not the configured interval. |
| `current_silent_skip` | Round-3 #2 | An expired `LEASED` row with `next_run_at = 'infinity'` never passes `jq.next_run_at <= now()` (`reaper.rs:110`), so it is neither reaped nor reported. |
| `current_silent_after_deferral` | One deferral can be followed by excessive silence | An older malformed row receives a typed deferral. With an eight-tick retry delay and a one-tick interval, the filter hides it for three further passes. The second row is reaped during this gap. |
| `current_attempt_budget` | Round-3 #5 (budget half) | A `PENDING` row with `attempt = max_attempts` passes `claim_ids.sql:60-75`. The claim leases `attempt + 1` (`claim.rs:186-195`). |
| `isolated_reclaim_identity` | New (N1): a claim instance's identity repeats | 1. `claim_prestart_jobs` by worker W (attempt 1). 2. The lease expires. 3. The reaper's prestart release decrements `attempt` (`release.rs:159-166` via `reaper.rs:650-680`). 4. W claims again, producing attempt 1 again. 5. The first task's `JobLeaseIdentity` (job, run, attempt, worker) now matches the new lease, so its heartbeat and `mark_job_running_for_lease` succeed. Replayed at library level on PostgreSQL 18; the runtime path (a stalled task surviving its lost lease) was not replayed. |

The `isolated_repeat_running` config follows the same reclaim through the new worker's mark-running call. A repeated mark from the stale handle then writes another `STAGE_CHANGED` event. This config restricts stale worker calls to that repeat so the earlier heartbeat cannot end the check first.

A known-failing `current_*` config can still hide a new break of the same invariant whose shortest counterexample is longer than the known one. The isolating configs (`isolated_*`, and the `mutant_*` configs, which turn the known gaps' proposal switches on) are how to see past a known finding. When you fix a code path, add an isolating config for the next one.

Two mutants show that `ExpiredWorkerFenced` can fail on code that review history broke:
- `mutant_r1_deferral` is the 79906c94 deferral that extended `lease_expires_at`. The old worker's heartbeat succeeds again.
- `mutant_heartbeat_unfenced` drops `heartbeat.rs:60`.

The `proposed_*` configs turn on every proposal switch. They pass, which shows each property can hold in this model. They are not a design decision.

Harness findings at the sync commit are listed under "Row-shape harness" below.

## Coverage record

**Sync commit:** `d5a44143` (branch `refactor/runledger-lease-decode-grnu.1`). The verification below was last confirmed to describe the code at this commit.

| Model step (LeaseHandoff.tla) | Code it stands for |
|---|---|
| `Claim` | `src/jobs/queue/claim_ids.sql:50-95` candidate lock (`FOR UPDATE SKIP LOCKED`), `src/jobs/queue/claim.rs:186-195` lease UPDATE, `claim.rs:438-450` `job_attempts` insert with `claim_origin` |
| `Heartbeat` | `src/jobs/queue/lifecycle/heartbeat.rs:43-60` |
| `MarkRunning` | `src/jobs/queue/lifecycle/progress.rs:67-78` and `:153-175` and the stage event at `:218-220`, including repeated calls |
| `Finish` | `src/jobs/queue/lifecycle/success.rs:71` checks expiry in the success UPDATE |
| `FailureLookup`, `FailureSettle` | `src/jobs/queue/lifecycle/failure.rs:41-81` locks and checks the row and samples the retry base time. `failure_transition.rs:349-384` dead-letters or `:615-651` schedules a retry using that locked identity. |
| `ReleaseLock`, `ReleaseUpdate` | `src/jobs/queue/release.rs:53-152` classify under `FOR NO KEY UPDATE`, then `release.rs:159-213` UPDATE and `:254-277` cleanup. Callers: `runledger-runtime/src/worker.rs:242`, `worker/execution.rs:259` |
| `ReaperPass` | `src/jobs/queue/reaper.rs:61-174` batch, `:71-113` lookup, `:111` order, `:222-252` deferral, `:650-695` per-row disposition, `reaper/batch.rs:17-82` (contention defer at `:64`), `failure_transition.rs:386-415` dead-letter, `:653-684` retry |
| Reaper cadence | `runledger-runtime/src/reaper/cadence.rs:38-51` |
| `DecodesOk` (opaque) | `src/jobs/rows/lease.rs:162-199` `decode_leased` (rejects non-finite `next_run_at` at `:189-191`), `src/jobs/queue/attempts.rs:57-109` |

Code-shape switches; the value at the sync commit is used in every `current_*` config:

| Switch | At sync commit | Other values |
|---|---|---|
| `DeferColumn` | `"next_run_at"` | `"lease_expires_at"` = 79906c94 |
| `ReaperOrder` | `"lease_expires_at"` | `"due_at"` = proposal `GREATEST(lease_expires_at, next_run_at)` |
| `ReaperSelectsNonFinite` | `FALSE` | proposal |
| `ReleaseFenced` | `FALSE` | proposal: worker UPDATE rechecks expiry; the reaper path stays unfenced |
| `FailureFenced` | `FALSE` | proposal: enforce expiry at either handler failure UPDATE and reject the whole settlement on mismatch |
| `HeartbeatFenced` | `TRUE` | `FALSE` only as a mutant |
| `ClaimChecksBudget` | `FALSE` | proposal |
| `IdentityNamesClaim` | `FALSE` | proposal: a lease identity names its claim instance |
| `ReaperOnTime` | scheduling assumption, not code | `TRUE` starts each pass the moment it is due |

## Does my change touch this?

Yes, if the diff touches a file in the coverage table. Also yes if it adds or changes any statement that writes these on a row that can be `LEASED`:
- `job_queue.status`, `attempt`, `worker_id`, `lease_expires_at` or `next_run_at`;
- the current attempt's `job_attempts` row.

These count as a change of shape:
- a predicate added to or removed from a covered `WHERE`;
- a statement moved to another transaction, or split or merged across transactions;
- a lock or `SKIP LOCKED` added or removed;
- a switch between `now()` and `clock_timestamp()`;
- a change to the reaper's `ORDER BY`, its filter, what a deferral writes, or its cadence;
- a new caller of a release path;
- a change to what makes a lease identity.

Formatting, comments, logging, and code that never writes those columns have no effect.

## Change it model-first

1. Before editing covered code, make the model describe the intended code. Change the action, keeping its `file:line` comments true, or flip the code-shape switch in every `current_*` config.
2. Run `check.sh` and read each `UNEXPECTED` with `/statechart`.
3. Change the code, run the harness, then ask for review.
4. When a finding is fixed, change its `expected.tsv` line, or remove its `known_violations.txt` line, in the same change, and cite the commit.
5. Never edit an invariant or a bound to make a config pass. If a promise changes on purpose, record the old wording, the new wording and the evidence (rustdoc, test, CHANGELOG).
6. A review finding about fencing, reaper progress, attempt budgets or persisted lease values that these checks did not report is a gap in the verification. Add a scenario or config that reproduces it, with its expected violation, before fixing the code.

## Bug or modeling error?

Replay the counterexample against the code at the cited `file:line`, one statement per step. If a step cannot happen in the code, the model is wrong. For example: the predicate differs, the statement waits on a lock, or the interleaving is impossible under the granularity rules below. Fix the model and say what was wrong.

If every step can happen, it is a bug. Report the steps in the code's words and the harm in one sentence. A cheap live replay through the public API is good evidence; keep it out of the committed tests unless the user asks:
- `claim_prestart_jobs`;
- aging `lease_expires_at` with SQL;
- `reap_expired_leases_with_diagnostics`;
- `heartbeat_job_for_lease`.

Granularity rules the model relies on:
- A claim is one step: candidate rows stay locked through the UPDATE and the `job_attempts` insert.
- A reaper pass is one step: every row it writes is locked by its own batch lookup until commit, and it uses the transaction's `now()`.
- Heartbeat, mark-running and successful completion each check expiry at their write.
- Worker release and handler failure each hold a row lock across two steps. The clock can reach expiry after lookup and before mutation.
- A statement that waits for a row lock evaluates its `WHERE` against the row as it is after the wait (READ COMMITTED).

## Moving the sync commit

1. Diff the covered files from the sync commit: `git diff d5a44143..HEAD -- <files in the coverage table>`.
2. Confirm that each coverage row still describes the code. Search for code that moved, and for new writers of the guarded columns.
3. Run both checks.
4. Then update the sync commit and the line references here.

Never move it for a check that could not be brought back in line. Use `/maintain-formal-verification-skill` (pstack) for drift that built up across commits made without this skill.

## Bounds and what is not covered

**Bounds:**
- Fencing scenarios: 1 job, 2 workers, at most 3 claims, 6 clock ticks, 4 passes.
- Reaper scenarios: 2 rows, 8 ticks, 6 passes.
- Always a batch of one, `max_attempts = 2`, lease duration 2 ticks.

**Not covered:**
- Cancel, compare-and-requeue, replay, workflow propagation, run advancement (`advance.rs` next run) and execution-resource claim cleanup.
- Lock modes and `lock_timeout` scope. Round-3 #3 (the release UPDATE runs after the lock cap is restored) and #6 (a stale release locks rows it cannot mutate) are outside the model.
- The decoder itself; the model takes it as the opaque input `Malformed`, and the harness covers it.
- Batches larger than one.
- Integer overflow (the harness covers `i32::MAX`).
- Worker runtime behavior after a lost lease.

## Row-shape harness

`tests/lease_row_shapes.rs` and `tests/lease_row_shapes/` are an ignored integration test. They run on one ephemeral PostgreSQL 18 database through `runledger_test_support`, using runtime-checked SQL only, so no `.sqlx` cache is involved.

**Entry points:**
- `claim_jobs` and `claim_prestart_jobs`, at limits 1 and 16;
- `reap_expired_leases_with_diagnostics`, at limits 1 and 16;
- `release_unstarted_job_claim`;
- `heartbeat_job_for_lease`.

**Cells.** Each cell takes a valid base row for its entry point and changes exactly one factor (or one labelled pair) to one value class. Batch entry points also get a healthy companion row. The factors and value classes are:
- `status`: every status;
- `attempt`, relative to `max_attempts = 3`: -1, 0, 1, max-1, max, max+1, and `i32::MAX`, plus `max_attempts = i32::MAX`;
- each lease timestamp: NULL, past, future, `'infinity'`, `'-infinity'`, and year 270000, which PostgreSQL accepts and chrono cannot represent;
- `worker_id`: NULL, blank, whitespace, tab, another owner;
- the current `job_attempts` row: absent, DIRECT or PRESTART, started or not, and a stale row at attempt+1;
- a legacy `STAGE_CHANGED(running)` event;
- `stage`.

**Oracle.** Both library read-backs and the entry point must complete without panicking. The batch companion must progress. With a reaper limit of one, either row can take the first slot, so the harness uses both calls. Valid reaper controls put the healthy companion first. The odd row must end in exactly one of these clauses:
- **(a)** an eligible candidate moved without a deferral report to a state that decodes through `get_job_by_id`, with a LEASED attempt at or below `max_attempts`;
- **(b)** byte-for-byte unchanged and reported: a row-specific error for single-row calls, including the required lease or attempt decode cause on malformed release; a captured WARN naming the job for claim; a `deferred_row_errors` entry for the reaper;
- **ReportedDeferral** (reaper only): reported with a typed `lease_decode_error`, and only `next_run_at`/`updated_at` changed. Evidence: the documented contract in `runledger/runledger-postgres/AGENTS.md` ("isolated and deferred via `job_queue.next_run_at`");
- **NotEligible**: decodes, unchanged, and outside the entry point's documented eligibility. That is a future `next_run_at`, or a live lease;
- **OutOfScope**: unchanged, and the status is one this entry point does not act on.

A schema-rejected probe is recorded as "unrepresentable". Every control must seed and decode, then complete its expected transition. Claim returns the job and persists its claim origin, reaping the base DIRECT attempt schedules a retry, release returns it to attempt zero and deletes the attempt row, and heartbeat renews the existing lease.

Known violating cells at the sync commit (64 lines in `known_violations.txt`):

| Entry point | Cells | Rejected behaviour | Likely source | Status |
|---|---|---|---|---|
| claim | 8 | A PENDING retry row with `attempt` = max or max+1 is claimed to attempt 4 or 5 of 3 | no budget guard in `claim_ids.sql:9-24`/`:60-75`; `claim.rs:188` | Finding: round-3 #5 |
| claim | 8 | `attempt = i32::MAX`: `attempt + 1` overflows (SQLSTATE 22003) and rolls back the whole batch, so the healthy row is not claimed either | `claim.rs:188`, rollback at `:145-147` | Finding: round-3 #5 |
| claim | 8 | A PENDING row with `next_run_at` = `'infinity'` or year 270000 is skipped with no warning | `claim_ids.sql:10`/`:61-62`, head inspection `claim.rs:316-317` | Finding (N4). The crate guide says malformed PENDING candidates are excluded "while logging bounded sanitized warnings". |
| reaper | 4 | An expired LEASED row with `next_run_at` = `'infinity'` or year 270000 is never selected or reported | `reaper.rs:110` | Finding: round-3 #2 |
| reaper | 6 | A LEASED row with `lease_expires_at` = NULL, `'infinity'` or year 270000 is never selected or reported | `reaper.rs:108-109` | Finding (N5). Same contract as round-3 #2: the reaper batch lookup decodes and rejects out-of-range timestamps, and reports per-row failures. |
| claim | 16 | An existing `job_attempts` row at attempt+1 hits `uq_job_attempts_job_run_attempt` (23505) and rolls back the whole batch | insert `claim.rs:438-457`, rollback `:156-157` | Oracle extension (N3). No stated promise covers attempt rows ahead of the queue row; owner decision. |
| heartbeat | 12 | Heartbeat renews rows that do not decode (bad `next_run_at`, `started_at` or `finished_at`), writing lease columns and a HEARTBEAT event | `lifecycle/heartbeat.rs:43-60` matches identity and expiry without decoding first | Oracle extension (N2). Heartbeat is not in the crate guide's list of decoded lease reads; owner decision. |
| heartbeat | 2 | Heartbeat renews a LEASED row whose attempt is above `max_attempts` | `lifecycle/heartbeat.rs:43-60` | Oracle extension. It follows from the claim budget gap. |

Values such as year 270000, ±infinity and a `job_attempts` row ahead of the queue row are what a non-library writer can leave. These checks do not establish whether the library itself can produce them.

**Limits.** The harness checks value domains, not fencing. Removing the heartbeat expiry fence leaves every harness cell passing: an expired lease is renewed into a state that decodes. Only the model catches that.

## How this verification was shown to fail

Its author ran these with the original verification model at the sync commit, against the real code, following this skill. A trial by an agent reading the skill cold is proposed and has not been run.

- **Removing `AND job_queue.lease_expires_at > clock_timestamp()` from `lifecycle/heartbeat.rs`.** The change touches `heartbeat.rs`, so the skill says to set `HeartbeatFenced = FALSE` in the `current_*` configs. `check.sh` then reported `UNEXPECTED` on `current_fencing` (`HeartbeatStep#5` instead of `ReleaseUpdateStep#6`) and on `isolated_reclaim_identity` (`#5` instead of `#8`).
- **Replacing the deferral of rows that fail decode in `reaper/batch.rs` with a no-op.** The harness reported 38 `BASELINE NEW` cells: the reported-deferral cells became silently skipped.

Both changes were reverted, and both checks returned to their baselines.
