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
| `NoSilentSkip` | An expired lease may be hidden for at most N passes after expiry or after its last reported retry becomes due. | The job stays `LEASED` with nothing in diagnostics, and its execution-resource claim stays reserved. |
| `EventualReap` | With a batch of one, a lease that decodes is reaped within N passes of expiring, even beside a row the decoder rejects on every pass. | One malformed row starves healthy expired leases. |
| `AttemptBudget` | A claim never leases an attempt beyond `max_attempts`. | A job runs past its attempt budget. |
| Row-shape oracle | Every entry point, given any persisted value class, either moves the row to a state that decodes, or leaves it unchanged and reports it. A healthy row in the same batch still progresses. | Panics, batch-wide rollbacks, or rows that are silently skipped forever. |

N is the number of rows in the scenario. The Nth missed pass for a healthy, due lease breaks `EventualReap`. A reaper report promises a retry at the transaction time plus the configured delay. Both counters resume when that deadline arrives. The original `NoSilentSkip` counted passes during the requested delay and flagged a retry due at tick 10 at tick 4. `current_silent_after_deferral` now covers the wait and the next due pass. An initially hidden row has no report granting a delay. A due row misses a pass whether the query filters it out or another row takes its batch slot.

## Run

```sh
runledger/runledger-postgres/verification/lease_handoff/check.sh                    # every config
runledger/runledger-postgres/verification/lease_handoff/check.sh current_fencing    # one config
cargo test -p runledger-postgres --test lease_row_shapes -- --ignored --nocapture   # harness; needs Docker
```

`check.sh` installs pinned Java (`java@temurin-25`) and TLC 1.7.4 through mise, and checks the jar's SHA-256. The first run needs the network. You can set `TLA2TOOLS` and `JAVA` to skip mise. Relative tool paths resolve from the directory where you invoke the script.

It runs every config in `expected.tsv` and compares the outcome: `pass`, or `violates:<Invariant>@<last step>#<states in TLC's shortest counterexample>`. TLC checks deadlocks before the time bound. The runner exits 0 only when every config matches, and it prints the directory that holds each config's TLC output (`<config>.out`).

The step and the length both matter. A new, shorter path to an already-known violation changes them, so it shows up as `UNEXPECTED` instead of hiding behind the known finding.

The harness (9–23 s on a warm build in recorded runs) passes only when its set of violating cells equals `runledger/runledger-postgres/tests/lease_row_shapes/known_violations.txt`. Otherwise it prints two lists, `BASELINE NEW` and `BASELINE FIXED`, and fails.

For both checks, a pass means "no new findings". It does not mean "no findings".

Read every counterexample, and any passing run you want to explain, with the pstack `/statechart` skill. It turns a TLC result into the shortest path in plain words and a state chart. Refer to it by name; its commands change between releases.

## Known findings at the sync commit

Each `current_*` config is the code at the sync commit. A `current_*` config that violates is a known finding. It is recorded in `expected.tsv`, not hidden.

| Config | Finding | Counterexample in the code's terms |
|---|---|---|
| `current_fencing`, `isolated_failure_settlement` | Handler failure can settle an expired lease | The worker locks and checks a live lease. While it holds the lock the clock reaches expiry. Both UPDATEs still match. The `isolated_failure_retry` and `isolated_failure_dead_letter` configs fence the other disposition so each stale write has its own trace. |
| `isolated_release` | Round-3 #4: worker unstarted release is not fenced at mutation time | 1. `claim_prestart_jobs`. 2. The clock reaches `lease_expires_at`. 3. The same worker calls `release_unstarted_job_claim`; `release.rs:157-218` has no `lease_expires_at > clock_timestamp()`, so it resets the row to `PENDING`. No reaper deferral is needed. |
| `current_reaper_progress` | Round-3 #1: reaper starvation | 1. An older expired row fails decode and is deferred via `next_run_at` (`reaper.rs:238-248`). 2. With `reaper_interval >= reaper_retry_delay_ms`, it is due again on the next pass. 3. It wins `ORDER BY lease_expires_at` (`reaper.rs:112`) every time. 4. The younger healthy lease is never reaped. |
| `current_malformed_batch` | A due malformed lease never gets reported | Two malformed leases compete for one slot. On three successive passes the older lease is due again and receives the only report. The younger lease reaches three missed passes. `proposed_malformed_batch` checks the same rows ordered by due time. |
| `current_reaper_progress_late_pass` | Round-3 #1, under a weaker condition | The same starvation with interval < retry delay, when one pass starts late (a pass takes time). What matters is the gap between pass starts, not the configured interval. |
| `current_mixed_retry`, `proposed_mixed_retry` | An infinite retry loses every slot to a permanently malformed finite retry | The current query filters out infinity. The proposal selects it but sorts it last. Both miss three consecutive reports for the infinite row. |
| `current_silent_skip` | Round-3 #2 | An expired `LEASED` row with `next_run_at = 'infinity'` never passes `jq.next_run_at <= now()` (`reaper.rs:111`), so it is neither reaped nor reported. |
| `current_attempt_budget` | Round-3 #5 (budget half) | A `PENDING` row with `attempt = max_attempts` passes `claim_ids.sql:60-75`. The claim leases `attempt + 1` (`claim.rs:187-196`). |

**Fixed: N1, repeated claim identity (`batter-grnu.10`).** The reaper's prestart release, or the worker's own, lowers `attempt`. A same-worker reclaim then repeats the job, run, attempt and worker, and a stale task's writes used to match the new claim. `job_queue.claim_generation` now tells them apart, so `IdentityNamesClaim` is `TRUE` in every `current_*` config. Three mutants turn it off, each beside a `current_*` config that passes with the code's own switches:

| Mutant (still violates) | Passes on the code |
|---|---|
| `mutant_reclaim_identity` | `current_reclaim_identity` |
| `mutant_worker_reclaim` | `current_worker_reclaim` |
| `mutant_repeat_running` | `current_repeat_running` |

N1 stays open in a mixed fleet until the last older process stops. The model does not cover that. Binaries built from 0.12.0 and from `master` at `eb40a16c` were run on the migrated schema, and both accepted a stale heartbeat.

The `*_worker_reclaim` configs freeze the clock and exclude the reaper. The zero-delay worker release returns to its caller, which can keep its copy of the identity across a same-worker reclaim. Without the generation, the shortest stale heartbeat takes eight states. `proposed_worker_reclaim` also passes. The reaper-only reclaim scenario remains independent.

The `*_repeat_running` configs follow the same reclaim through the new worker's mark-running call. Without the generation, a repeated mark from the stale handle writes another `STAGE_CHANGED` event. They restrict stale progress lookups to an already-running reclaim. Once a lookup locks the row, its update can always finish and release the lock, including when the fence refuses the write.

A known-failing `current_*` config can still hide a new break of the same invariant whose shortest counterexample is longer than the known one. The isolating configs (`isolated_*`, and the `mutant_*` configs, which turn the known gaps' proposal switches on) are how to see past a known finding. When you fix a code path, add an isolating config for the next one.

The mutant configs check the historical deferral and specific changes to time handling.

- `mutant_r1_deferral` extends the expired lease. The shortest stale write is a heartbeat.
- `mutant_progress_lookup_only` and `mutant_success_lookup_only` retain the live lookup and omit the respective write fence. Each admits a write after expiry under the held row lock.
- `mutant_dead_letter_predicate_only` records a stale terminal audit write after the fenced UPDATE matches zero rows.
- `mutant_heartbeat_unfenced` removes the expiry predicate.
- `mutant_heartbeat_transaction_time` checks expiry against the transaction's start. TLC finds a heartbeat that begins before expiry and writes after the wall clock reaches expiry.
- `mutant_retry_never_due` reports the normal retry but persists infinity. With two rows and a retry promised for tick 10, the third hidden pass at tick 12 breaks `NoSilentSkip`.

The `proposed_*` configs turn on every proposal switch. The mixed-retry configuration fails. Ordering by the greater of expiry and retry time satisfies the finite two-row scenario and still starves an infinite retry beside a permanently malformed row.

Harness findings at the sync commit are listed under "Row-shape harness" below.

## Coverage record

**Sync commit:** pending. This describes PR 1 of `batter-grnu.10`, based on `0faf3bea`. When PR 1 is committed, follow [Moving the sync commit](#moving-the-sync-commit) and record its hash. The previous sync commit was `d5a44143`.

| Model step (LeaseHandoff.tla) | Code it stands for |
|---|---|
| `Claim` | `src/jobs/queue/claim_ids.sql:50-95` candidate lock (`FOR UPDATE SKIP LOCKED`), `src/jobs/queue/claim.rs:187-196` lease UPDATE, `claim.rs:470-482` `job_attempts` insert with `claim_origin`. `trg_job_queue_status_transition` (`202611300001_job_claim_generation.up.sql`) advances `claim_generation` in the same UPDATE. |
| `HeartbeatBegin`, `Heartbeat` | `src/jobs/queue/lifecycle/heartbeat.rs:23-48` starts the transaction, then renews from transaction time with a wall-clock fence at the UPDATE. |
| `ProgressLookupStep`, `MarkRunning` | `src/jobs/queue/lifecycle/common.rs:57-91` locks and matches the identity, then `progress.rs:66-78`, `:154-176` and the stage event at `:220`, including repeated calls |
| `SuccessLookupStep`, `Finish` | `src/jobs/queue/lifecycle/common.rs:57-91` locks and matches the identity. `success.rs:71` checks expiry in the success UPDATE |
| `FailureLookup`, `FailureRetryStep`, `FailureDeadLetterStep` | `src/jobs/queue/lifecycle/failure.rs:41-84` locks and checks the row and samples the retry base time. `failure_transition.rs:249-286` dead-letters or `:517-555` schedules a retry using that locked identity. |
| `ReleaseBegin`, `ReleaseLock`, `ReleaseUpdate` | `src/jobs/queue/release.rs:55-155` classify under `FOR NO KEY UPDATE` (the generation at `:134`), then `release.rs:157-218` UPDATE and `:259-282` cleanup. Callers: `runledger-runtime/src/worker.rs:236`, `worker/execution.rs:244` |
| `ReaperPass` | `src/jobs/queue/reaper.rs:61-176` batch, `:71-114` lookup (which reads the generation for prestart release), `:112` order, `:224-254` deferral, `:653-699` per-row disposition, `reaper/batch.rs:17-82` (contention defer at `:64`), `failure_transition.rs:288-317` dead-letter, `:557-588` retry |
| Reaper cadence | `runledger-runtime/src/reaper/cadence.rs:38-51` permits either observer outcome after a full batch with progress. Saturated observers wait one interval. |
| `DecodesOk` (opaque) | `src/jobs/rows/lease.rs:162-199` `decode_leased` (rejects non-finite `next_run_at` at `:189-191`), `src/jobs/queue/attempts.rs:57-109` |

Code-shape switches; the value at the sync commit is used in every `current_*` config:

| Switch | At sync commit | Other values |
|---|---|---|
| `DeferColumn` | `"next_run_at"` | `"lease_expires_at"` = 79906c94, `"infinite_next_run"` tests a permanently hidden retry |
| `ReaperOrder` | `"lease_expires_at"` | `"due_at"` = proposal `GREATEST(lease_expires_at, next_run_at)` |
| `ReaperSelectsNonFinite` | `FALSE` | proposal |
| `ReleaseFenced` | `FALSE` | proposal: worker UPDATE rechecks expiry; the reaper path stays unfenced |
| `FailureRetryFenced`, `FailureDeadLetterFence` | `FALSE`, `"none"` | Retry uses a one-row fetch. For terminal settlement, `"predicate"` leaves the queue untouched on expiry but still commits the dead letter, attempt and events. Only `"checked"` aborts the transaction on zero affected rows. |
| `ProgressWriteFenced`, `SuccessWriteFenced` | both `TRUE` | Disable the write predicate for either operation while retaining its live lookup. |
| `HeartbeatFence` | `"wall"` | `"transaction"` and `"none"` are mutants |
| `ClaimChecksBudget` | `FALSE` | proposal |
| `IdentityNamesClaim` | `TRUE` | `FALSE` = `d5a44143`, where the identity was only job, run, attempt and worker |
| `ReaperOnTime` | scheduling assumption, not code | `TRUE` starts each pass the moment it is due |

## Does my change touch this?

Yes, if the diff touches a file in the coverage table. Also yes if it adds or changes any statement that writes these on a row that can be `LEASED`:
- `job_queue.status`, `attempt`, `worker_id`, `claim_generation`, `lease_expires_at` or `next_run_at`;
- the current attempt's `job_attempts` row.

These count as a change of shape:
- a predicate added to or removed from a covered `WHERE`;
- a statement moved to another transaction, or split or merged across transactions;
- a lock or `SKIP LOCKED` added or removed;
- a switch between `now()` and `clock_timestamp()`;
- a change to the reaper's `ORDER BY`, its filter, what a deferral writes, or its cadence;
- a new caller of a release path;
- a change to what makes a lease identity, including `trg_job_queue_status_transition` or its function.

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
- Heartbeat retains its BEGIN time across ticks and lock waits. It checks wall time at the UPDATE and writes the renewal from BEGIN time. Mark-running and success each lock a live lease, then check wall time again in their UPDATE. Reaper passes skip the row between lookup and write.
- Worker release and handler failure each hold a row lock across two steps. The clock can reach expiry after lookup and before mutation. Worker release fixes its retry deadline at BEGIN, before it can wait for the row lock. Shutdown uses zero delay and a running-progress failure uses one model tick.
- A statement that waits for a row lock evaluates its `WHERE` against the row as it is after the wait (READ COMMITTED).

## Moving the sync commit

1. Diff the covered files from the sync commit: `git diff <sync commit>..HEAD -- <files in the coverage table>`.
2. Confirm that each coverage row still describes the code. Search for code that moved, and for new writers of the guarded columns.
3. Run both checks.
4. Then update the sync commit and the line references here.

Never move it for a check that could not be brought back in line. Use `/maintain-formal-verification-skill` (pstack) for drift that built up across commits made without this skill.

## Bounds and what is not covered

**Bounds:**
- Managed-worker fencing scenarios use one job, two workers, at most three claims, six clock ticks and four passes. Release and settlement end the managed task. The public copied-identity scenarios retain the caller across release, with two claims, zero clock ticks and zero reaper passes. Other interleavings between multiple copies of a public identity are outside these bounds.
- Reaper scenarios use 2 rows with a clock bound of 8 and 6 passes. The long-deferral pair uses a clock bound of 14 and 14 passes to cover retries due at tick 10.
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

**Cells.** Each cell takes a valid base row for its entry point and changes exactly one factor (or one labelled pair) to one value class. Batch entry points also get a healthy companion row. Setup checks the expected PostgreSQL constraint or NOT NULL column for each unrepresentable seed. Unexpected setup failures fail the run. The factors and value classes are:
- `status`: every status; later-run probes carry an earlier run’s completed attempt and running event. Receipts, audit entries and claim warnings name the seeded job, run and attempt. Single-row probes also present a prior run, a prior attempt or a prior claim. Each differs from the seeded row in exactly one field. The prior claim has the same job, run, attempt and owner and the previous generation, which is N1. Every row is seeded with a non-zero generation.
- `attempt`, relative to `max_attempts = 3`: -1, 0, 1, max-1, max, max+1, and `i32::MAX`, plus `max_attempts = i32::MAX`;
- each lease timestamp: NULL, past, future, `'infinity'`, `'-infinity'`, and year 270000, which PostgreSQL accepts and chrono cannot represent;
- `worker_id`: NULL, blank, whitespace, tab, another owner;
- the current `job_attempts` row: absent, DIRECT or PRESTART, started or not, and a stale row at attempt+1;
- a legacy `STAGE_CHANGED(running)` event;
- for release and both reaper limits, running attempts with finite start times before, at and after the last heartbeat, as well as ±infinity or year 270000 in the DIRECT and WORKER_PRESTART start markers and the DIRECT legacy fallback. Renewed attempts place the claim before execution, execution before the last heartbeat, and expiry last. Normally started attempts carry both the marker and running event. A persisted marker takes precedence over a later event. Without a DIRECT marker the first running event determines execution start, including when another follows a renewal. Marker precedence is exercised with both orders across a renewal. Retry claim seeds retain the preceding attempt, its retry audit and event, and later runs retain their previous dead letter. Non-finite and out-of-range starts require `TimestampOutOfRange { field: ExecutionStartedAt }`. Finite starts verify the reaper’s `started_without_renewal_heartbeat` classification;
- `stage`: queued, scheduled, running, completed and a nonblank unknown value.

**Oracle.** Seeded status, owner, attempt and timestamps determine the permitted read and rejection independently of the library decoder. Single-fault cells require their exact typed cause. Malformed persisted queue and attempt data require an internal query error wherever the entry point exposes its category. Each operation can report any applicable fault in the data it reads. A queue read can report a range error on a forbidden timestamp. Settlement can also report an independently missing attempt, and claim can report a due job’s exhausted budget alongside a malformed queue shape. Unknown stages use the separate `job.invalid_stage` diagnosis. Both library read-backs and the entry point must complete without panicking. Active lease expiry and cancellation quiescence are checked through their status-specific accessors. Every claim and reaper call must respect its own limit, including deferred reaper rows. The oracle compares each changed heartbeat with the expected renewed shape, including its typed read-back cause, even when the attempt exceeds its budget. Every successful queue transition must preserve the columns it does not own. A claim must raise `claim_generation` by exactly one, and every other write must leave it unchanged. It records any mutation followed by a single-row error independently of eligibility. It records failed batch calls independently of companion progress. Its baseline retains each batch error’s category, exact code, SQLSTATE, constraint and typed detail, including absent values. An unconfirmed commit has its own classification. Each batch must return the healthy companion. The harness reads both rows before and after each committed call, including between limit-one passes. The pre-deadline and first-due reaper passes check both library reads and durable transitions. A reported retry’s stored transaction time is checked even if the read-back finishes after its deadline. A missing intermediate row enters the cell result and the matrix continues. The healthy companion must decode with its seeded identity before the first call. The snapshot reads the migrated column types for all four tables and preserves SQL NULL separately from JSON `null`, including in the enqueue request. A reported companion must complete the same verified transition as a probe, including its retry deadline. An unreported companion must retain its original row, attempts and events even on a batch error. A claim that encounters a rejected PENDING row must leave it intact, log a WARN naming its job, run, attempt and seeded cause, and give the companion a slot on the first call. With a reaper limit of one, either row can take the first slot, so the harness uses both calls. Valid reaper controls put the healthy companion first. The odd row must end in exactly one of these clauses:
- **(a)** an eligible candidate moved without a deferral report to a state that decodes through `get_job_by_id`, with a LEASED attempt at or below `max_attempts`. A successful claim returns the leased probe exactly once, increments its attempt by one and returns a lease whose stage, identity and timestamps match the raw persisted record. The first claim sets the run’s start time to its heartbeat. Retry claims retain that original time, and each new attempt records its own lease time. The same raw-record comparison applies to both library read-backs. Its initial lease must last the requested 30 seconds from the persisted heartbeat. Every captured claim warning must use bounded fields naming the current job, run, attempt and typed cause. A warning must identify a pending row at the start of that call that the call skips. A claim pass may emit at most 16 individual malformed-row warnings. Each warning field may occur once. A reported SQLSTATE for a next-attempt conflict must be `23505`. The lease-cause field accepts the exact seeded error variant, either directly or wrapped in `Some`. It can identify a refusal on its own. Budget, stage and conflict codes belong in the error-code field. When present, the text must match a checked diagnostic template, and raw row or error fields fail the cell. A skip warning must report its seeded record fault, a collision on the next attempt key, or an exhausted budget. The budget is exhausted when the pending attempt equals or exceeds the maximum. The collision can be reported with the row-specific unique-violation code while the healthy row is claimed;
- **(b)** byte-for-byte unchanged and reported: a row-specific error for single-row calls, including the required lease or attempt decode cause on malformed release; a captured WARN naming the job and its decode cause for claim; a `deferred_row_errors` entry for the reaper;
- **ReportedDeferral** (reaper only): the cause must match the decode error. Only `next_run_at` and `updated_at` may change. The latter must lie between database-clock samples around the calls and the former must be exactly one configured delay later. Evidence: the documented contract in `runledger/runledger-postgres/AGENTS.md` ("isolated and deferred via `job_queue.next_run_at`");
- **NotEligible**: decodes, unchanged, and outside the entry point's documented eligibility. Batch selection excludes future schedules and live leases. Heartbeat and worker release require a live lease held by the caller. Release also requires an unstarted prestart attempt. On a decoded non-leased job, release reports that the operation is inapplicable and heartbeat reports an owner mismatch;
- **OutOfScope**: unchanged, and the status is one this entry point does not act on.

A reaper receipt must name the original job, run, attempt and owner. Its disposition must match the release, retry or terminal transition persisted on the same run. A retry's returned deadline must equal the persisted deadline. Appended audit payloads must have the event-specific shape and agree on the lease owner, expiry failure, start classification, release reason and retry timing as applicable. A terminal reap must persist the job, run, attempt, payload, checkpoint and failure in the dead letter and return matching terminal records. Retry and terminal reaps must finish the matching attempt with the expiry failure at the queue update time and preserve the other attempts. Later-attempt cells include a completed earlier attempt, including a prestart release at each reaper limit. Worker and reaper releases remove exactly the released attempt. A reaper release is due immediately at its persisted update time. Successful probes and controls check the new audit events against the job, run and attempt, preserving the previous event records. Each eligible heartbeat must grant the requested renewal. Only its heartbeat, expiry and update timestamps and its appended event may change. An over-budget heartbeat can leave the row intact with a budget refusal. An eligible single-row probe that receives a refusal fails.

A schema-rejected probe is recorded as "unrepresentable". Every control must seed and decode, then complete its expected transition. Claim returns the job and persists its claim origin, reaping the base DIRECT attempt schedules a retry, worker release returns it to attempt zero, deletes the attempt row and schedules the requested 1,000 ms delay from the persisted `updated_at`, and heartbeat grants the requested 30 seconds from a persisted heartbeat inside the database-clock window.

Known violating cells at the sync commit (72 entries in `known_violations.txt`):

| Entry point | Cells | Rejected behaviour | Likely source | Status |
|---|---|---|---|---|
| claim | 4 | An unknown nonblank stage rolls back both the claim and its healthy companion at both limits and both entry points | The candidate check validates lease columns. The returned queue record is the first claim-side reader to parse the stage. | Known batch-isolation finding. |
| heartbeat | 1 | A heartbeat renews a row whose unknown stage prevents read-back | The renewal SQL matches the live lease identity. | Same extension as the malformed heartbeat cells below. |
| claim | 8 | A PENDING retry row with `attempt` = max or max+1 is claimed to attempt 4 or 5 of 3 | no budget guard in `claim_ids.sql:9-24`/`:60-75`; `claim.rs:189` | Finding: round-3 #5 |
| claim | 8 | `attempt = i32::MAX`: `attempt + 1` overflows (SQLSTATE 22003) and rolls back the whole batch, so the healthy row is not claimed either | `claim.rs:189`, rollback in `claim_jobs_inner` | Finding: round-3 #5 |
| claim | 8 | A PENDING row with `next_run_at` = `'infinity'` or year 270000 is skipped with no warning | `claim_ids.sql:10`/`:61-62`, head inspection `claim.rs:348-349` | Finding (N4). The crate guide says malformed PENDING candidates are excluded "while logging bounded sanitized warnings". |
| reaper | 2 | An expired lease with an externally seeded finite future retry is silently skipped, with no prior report granting a delay | `reaper.rs:111` | Live at limits 1 and 16. A separate test observes a real deferral, a silent pass during its granted delay, and another typed report at the deadline. |
| reaper | 4 | An expired LEASED row with `next_run_at` = `'infinity'` or year 270000 is never selected or reported | `reaper.rs:111` | Finding: round-3 #2 |
| reaper | 6 | A LEASED row with `lease_expires_at` = NULL, `'infinity'` or year 270000 is never selected or reported | `reaper.rs:109-110` | Finding (N5). Same contract as round-3 #2: the reaper batch lookup decodes and rejects out-of-range timestamps, and reports per-row failures. |
| claim | 16 | An existing `job_attempts` row at attempt+1 hits `uq_job_attempts_job_run_attempt` (23505) and rolls back the whole batch | insert `claim.rs:470-489`, rollback in `claim_jobs_inner` | Oracle extension (N3). No stated promise covers attempt rows ahead of the queue row; owner decision. |
| release | 1 | A worker releases its expired unstarted lease, resets the attempt and requeues the job | `release.rs:157-218` updates without an expiry fence | Finding: round-3 #4, also exposed by `isolated_release`. |
| heartbeat | 12 | Heartbeat renews rows that do not decode (bad `next_run_at`, `started_at` or `finished_at`), writing lease columns and a HEARTBEAT event | `lifecycle/heartbeat.rs:31-48` matches identity and expiry without decoding first | Oracle extension (N2). Heartbeat is not in the crate guide's list of decoded lease reads; owner decision. |
| heartbeat | 2 | Heartbeat renews a LEASED row whose attempt is above `max_attempts` | `lifecycle/heartbeat.rs:31-48` | Oracle extension. It follows from the claim budget gap. |

Values such as year 270000, ±infinity and a `job_attempts` row ahead of the queue row are what a non-library writer can leave. These checks do not establish whether the library itself can produce them.

**Limits.** The live harness checks seeded timestamps, including already-expired heartbeat and release calls. The model checks expiry between BEGIN and UPDATE and explores same-worker reclaim interleavings.

## Live claim-identity tests

These run in the normal native suite, against PostgreSQL 18:

- `tests/claim_identity.rs` calls every function that takes a lease identity, after both a reaper and a worker release. The stale and current identities differ only in generation. The stale call must be refused and must leave the job, attempts, events and dead letters unchanged. The same call with the current identity must succeed. It also covers a heartbeat that waits on the row lock through a release and reclaim.
- `tests/status_trigger.rs` checks that both startup paths refuse a missing, disabled or miswired trigger.

The test-only constructor `jobs::test_support::job_lease_identity` needs the `test-support` feature. `job_continuation`, `job_lease_decode` and `lease_row_shapes` use it and declare `required-features`. The crate turns the feature on for its own tests with a self dev-dependency, so plain `cargo test` in the workspace runs them. Packaging drops that dependency, so the published package skips those three targets instead of failing to compile them. Give any new target that uses the constructor the same `required-features`.

Not covered: old and new processes running at the same time, and replacement of the trigger function's body.

## How this verification was shown to fail

Its author ran these with the original verification model at the sync commit, against the real code, following this skill. A trial by an agent reading the skill cold is proposed and has not been run.

- **Removing `AND job_queue.lease_expires_at > clock_timestamp()` from `lifecycle/heartbeat.rs`.** The original model represented that change with `HeartbeatFenced = FALSE`. The current switch is `HeartbeatFence = "none"`. `check.sh` then reported `UNEXPECTED` on `current_fencing` (`HeartbeatStep#5` instead of `ReleaseUpdateStep#6`) and on `isolated_reclaim_identity`, now `mutant_reclaim_identity` (`#5` instead of `#8`).
- **Replacing the deferral of rows that fail decode in `reaper/batch.rs` with a no-op.** The harness reported 38 `BASELINE NEW` cells: the reported-deferral cells became silently skipped.

Both changes were reverted, and both checks returned to their baselines.
