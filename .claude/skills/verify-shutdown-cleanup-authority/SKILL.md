---
name: verify-shutdown-cleanup-authority
description: Model-check (TLA+) that Batter's supervisor runs dependency finalizers, stops support-through-drain work and reports a ShutdownOutcome only when managed runtimes are proven stopped, across every interleaving of stop clocks and job-callback interruptions. Use before finishing any change to the stop clock in batter-core lifecycle/state.rs, ManagedDisposition or ManagedObserver, the managed driver, the coordinator's drain/freeze/cleanup decision, ShutdownOutcome classification, batter-runledger's NativeReport or stop wiring, or runledger-runtime's shutdown request state, callback-interruption history and settlement classification.
---

# Verify shutdown cleanup authority

Sync commit: `dddf0f1eebc435c6373e59bea0127cda1caeb0b0`

A TLA+ model of how one supervisor and its managed Runledger runtimes agree on
when a stop began, checked by TLC over every order of their steps. It exists
because the argument that finalizers are safe spans three packages and several
tasks that each read the stop clock at a different moment, and tests reach only
the orders someone scheduled.

## What is checked

Each rule is an invariant in `model/CleanupAuthority.tla`.

| Rule | In plain words | Harm if it breaks |
| --- | --- | --- |
| `FinalizersRunOnlyWhenProvenStopped` | Finalizers run only when every managed runtime joined its tracked work and no job callback was interrupted at or after the instant any stop began. Interruptions strictly before that instant are accepted only for runtimes registered through `register_in_assuming_owned_callbacks`. | A finalizer closes a pool that work left behind by an interrupted callback still uses. |
| `FinalizersRequireObservedWrappers` | The coordinator joined every direct wrapper without requesting its abort before cleanup. | A late native settlement could otherwise hide an aborted wrapper. |
| `SupportStopsEarlyOnlyWhenProvenStopped` | Support-through-drain work is stopped during drain only under that same proof. Otherwise it runs until forced cancellation. | Support work stops while leftover callback work still depends on it. |
| `OutcomeMatchesWhatHappened` | `Clean` means no callback was ever interrupted and finalizers succeeded. `CleanedUpAfterEarlierInterruptions` means finalizers succeeded, every interruption was strictly earlier, and nothing was force-cancelled. `CleanupSkippedAfterEarlierInterruptions` means finalizers were skipped, every runtime stopped cleanly, and a conservatively registered runtime had earlier interruptions. | An application exits with success, or picks the wrong recovery, after a stop that was not what the variant says. |
| `OverlapClosesAdmission` | Once a settled runtime's interruption is known to fall at or after the stop clock, process admission is closed. | New process-scope or periodic work is admitted beside work that may have leaked. |
| `RuntimeReportHonorsEnclosingClock` | A Runledger report permits cleanup, or blames only earlier interruptions, only when no callback was interrupted after the runtime began stopping or at or after the enclosing clock sampled when the report is consumed. | Runledger used without Batter's second check hands out a cleanup permit for an interruption that happened during the stop. |
| `FrozenRecordsHonorClock` | Every finished record in the process report reflects the same stop clock read after all outcomes were captured. | A component can appear to permit cleanup even when evidence from its peer makes that interruption stop-time. |

"The instant any stop began" is the earliest of: the application's shutdown
request, any driver's drain request, and any runtime's own stop. The code learns
a runtime's own stop time late, when the driver calls the stop closure. The
model tracks the true value from the start (`trueStop`) and holds the code to it.

## When to run it

Run it when a change touches a file in the coverage table, and always when a
change adds a place that writes or reads the stop clock, changes which lock
guards a step, or changes what happens between two reads of managed settlement.

```sh
bash .claude/skills/verify-shutdown-cleanup-authority/check.sh
```

Add `--mutants` after any edit to the model. Add `--deep` before relying on a
change to comparison operators or clock arithmetic.

- It needs Java 11 or later (`java` on `PATH`, `JAVA`, or `mise`) and
  `tla2tools.jar` 1.7.4. The script downloads the jar once to
  `~/.cache/batter-formal/` and checks its SHA-256. Set `TLA2TOOLS_JAR` to use
  a copy you already have. Relative jar paths start at the invocation directory.
- `--deep` adds a third instant. `--mutants` checks each deliberately broken
  variant against the rule it should violate. Both increase verification time.
- The check is not part of `scripts/verify.sh`.

## Reading the result

**`ok` on every line.** The rules hold for the model at the stated bounds. That
covers the model, not the Rust code: read "What this does not cover".

**`ANCHOR ...`, exit 2.** A code line the model was written against changed or
moved. Nothing was model-checked. Go to "When an anchor fails".

**`FAIL ... rule X is broken`, exit 1.** TLC found an order of steps that breaks
the rule. The script prints the action names and saves TLC's output to
`last-failure.out` beside this file.

Read every violation with the pstack `/statechart` skill, not from the raw
trace (in Claude Code the skill is `pstack:statechart`). Give it `model/CleanupAuthority.tla`, the view `model/view.mjs` and the
trace config the script names:

- `model/TraceOne.cfg` has one runtime. `/statechart` read a violation from it
  in 8 seconds. The script tries it for you and says when a rule breaks there.
- `model/Trace.cfg` has two runtimes and no component symmetry, so its path is
  a real sequence of steps. `/statechart` checks with one worker and did not
  finish it in 15 minutes here. Use it only when the violation needs a peer
  runtime, and start from the action names the script printed.

Run `node --test .claude/skills/verify-shutdown-cleanup-authority/model/view.test.mjs`
to check how the view identifies the runtime from a change in pending reads.
The view turns each state and step into the words of this repo. It exports a
title, state labels and step labels; if `/statechart` rejects it, follow that
skill's current view rules. The model has far more states than `/statechart`
draws as a whole chart, so expect bug paths and a state count, never a full
chart, including when every rule holds.

Then decide whether the path is a real bug or a modeling error. Walk it one
step at a time. Each action in the model names the function it stands for.

- For each step, open that function and confirm the step can happen in the
  state the path gives. For each pair of neighbouring steps taken by different
  tasks, confirm no lock, await or ownership rule in the code forbids that
  order. One model action is one critical section; the merged ones say why
  merging is sound.
- If a step cannot happen in the code, the model is wrong. Add the missing
  guard or split the step, cite the code in the action's comment, and rerun
  with `--mutants`.
- If every step can happen, the code breaks the rule. When the path depends on
  your change, fix the change. When it does not, report it to the user with the
  path in the code's words. Do not weaken a rule, the ground-truth definitions
  (`OverlapsStop`, `ProvenStopped`) or the model to get a pass, and do not
  change product code the user did not ask you to change.

**`NOTE: covered files changed since sync commit`.** The anchors still match
but a covered file differs from the last confirmed commit. Read the diff of
each listed file against the coverage table before you trust the pass.

## Coverage

Paths: core = `crates/batter-core/src/lifecycle`, native =
`runledger/runledger-runtime/src`, adapter = `crates/batter-runledger/src/lib.rs`.

| Model element | Code it stands for |
| --- | --- |
| `clock`, `latestPrior`, `failed`, `CoreRequestSince` | core `state.rs`: `StopClock`, `AdmissionState::request_drain`, `Shared::request`, `Shared::request_since` |
| `Reconcile`, `AllowsCleanup`, `StoppedCooperatively` | core `managed/report.rs`: `ManagedDisposition::reconcile_stop_clock`, `allows_dependency_cleanup`, `stopped_cooperatively` |
| `SnapshotAllowsCleanup` | core `managed/report.rs`: `ManagedObserver::snapshot`, `ManagedOutcome::allows_dependency_cleanup` |
| `DriveLeavesWait`, `DriveRequestsDrain`, `DriveCallsNativeStop`, `DrivePublishesNativeClock`, `DriveSeesEarlierClock`, `DriveFinishes` | core `managed/drive.rs`: `drive`, `propagate_stop`, `settle_with_clock`, `record_settlement`; core `state.rs`: `Shared::record_managed_prior_interruption`, `Shared::stop_before` |
| `WrapperReturns` | core `managed.rs`: the wrapper future in `Registration::prepare`; core `managed/report.rs`: `ManagedObserver::wait`, `ManagedOutcome::clean_stop_disposition`; core `tasks.rs`: `TaskSet::record_exit` |
| `ShutdownRequested`, `CoordinatorStartsDrain` | core `capability.rs`: `ShutdownHandle::request`; core `lifecycle.rs`: `wait_for_shutdown` and the drain request after it |
| `SupportCheckBegins`, `SupportCheckReads`, `DrainPhaseEnds` | core `tasks.rs`: `TaskSet::drain_phase`, `ordinary_work_settled`, `unfinished`; core `state.rs`: `Shared::close_support`, `Shared::force_cancel` |
| `UnfinishedWrappersAborted`, `FreezeCaptures`, `FreezeReconciles` | core `tasks.rs`: `TaskSet::abort_unfinished`, `finish`; core `managed.rs`: `freeze` and `freeze_records` capture raw outcomes, then apply one clock to every record |
| `FinalizersDecided`, `Classify` | core `lifecycle.rs`: the `unsafe_exit` decision; core `report.rs`: `ShutdownReport::classification` |
| `CallbackInterrupted` | native `settlement.rs`: `TaskRegistry::record_callback` and the best-effort abort branch of `collect`; native `shutdown.rs`: `ShutdownSignal::sample_stopping_at` |
| `NativeStopsOnItsOwn` | native `shutdown.rs`: `ShutdownSignal::request_with`; native `supervisor.rs`: `SupervisorShutdown::request_shutdown` |
| `DriveCallsNativeStop` (native half) | adapter `register_impl` stop closure; native `shutdown.rs`: `ShutdownSignal::request_enclosing_since`, `ShutdownState::record_request` |
| `NativeSnapshots`, `NativeClassifies`, `Historical`, `NativeDisposition` | native `TaskRegistry::settlement_snapshot` harvests joins before `CallbackHistory::snapshot` reads the clock under the registry lock. Both paths through `classify_with_policy` call `DescendantObservations::finalize` to apply the clock at consumption. The adapter maps that classification in `ReportFuture::poll` and `NativeReport::disposition`. |

`anchors.tsv` lists the exact lines these elements were written against. The
script fails when one changes.

## When an anchor fails

1. Read the diff of the named line and the function around it.
2. If behavior is unchanged (a rename, a move, reformatting), update the text
   or count in `anchors.tsv` and run the check.
3. If behavior changed, make the same change in the named model element, update
   the anchor, and run `check.sh --mutants`. A rule that now breaks is the
   result you were looking for: read it as described above.
4. If the change adds a step the model has no action for, add the action. Give
   it one critical section, name its function in a comment, and add an anchor.
   These need a new action: a new writer or reader of the stop clock, a new
   path that publishes managed settlement, a new condition under which
   finalizers run.
5. If the change is meant to alter a rule itself, such as treating an
   interruption at the same instant as the stop as earlier, stop. That changes
   a documented contract in `docs/guarantees.md`. Ask the user before touching
   `OverlapsStop`, `ProvenStopped` or a rule.

Move the sync commit in this file only after the check passes with `--mutants`
on a commit that contains the change and you have confirmed each row of the
coverage table against that commit. An uncommitted change cannot be the sync
commit.

## Broken variants

`check.sh --mutants` sets the `Mutation` constant to each of these and expects
the named rule to fail. Add a variant when you add a rule or a guard, so no
rule exists that has never been seen to fail.

| `Mutation` | The break in the code | Rule that catches it |
| --- | --- | --- |
| `no_core_reconcile` | core skips disposition reconciliation in observers and in the frozen process records | `FinalizersRunOnlyWhenProvenStopped`, `OutcomeMatchesWhatHappened` |
| `reconcile_strict_gt` | `reconcile_stop_clock` compares with `>` in place of `>=` | `FinalizersRunOnlyWhenProvenStopped` |
| `no_fail_on_tighten` | `request_drain` ignores the result of `StopClock::tighten` | `OverlapClosesAdmission` |
| `support_without_settled_work` | `drain_phase` drops `tasks.ordinary_work_settled(coordinator)` | `SupportStopsEarlyOnlyWhenProvenStopped` |
| `cleanup_ignores_abort` | `unsafe_exit` drops `!abort_requested.is_empty()` | `FinalizersRequireObservedWrappers` |
| `conservative_permits_prior` | `permits_cleanup_under` ignores the policy | `FinalizersRunOnlyWhenProvenStopped` |
| `native_reconcile_le` | `PriorRing::reconcile` keeps `at <= started` as historical | `RuntimeReportHonorsEnclosingClock` |
| `native_ignores_enclosing` | the report is reconciled without the enclosing clock | `RuntimeReportHonorsEnclosingClock` |
| `native_snapshot_only` | classification uses only the cutoff captured when the driver queued the report | `RuntimeReportHonorsEnclosingClock` |
| `per_record_cutoff` | the coordinator reads the clock separately for each captured outcome | `FrozenRecordsHonorClock` |

The native variants exercise Runledger's own classifier. The process also
reconciles dispositions against its clock, so a process-level check alone can
miss an invalid permit issued to a direct native caller.

## Bounds and assumptions

- Two managed runtimes on one supervisor. Instants 0..1 by default, so any two
  events can be strictly ordered either way or share an instant. `--deep` uses
  0..2.
- Every interleaving of the modelled steps, with no fairness: any task may
  stall for any length of time, and every allowance may elapse at any moment.
- The runtime stays alive and `Instant` is monotonic.
- The root's promise behind `register_in_assuming_owned_callbacks` is taken as
  true. No tool can check it; the model checks what the code concludes from it.
- The adapter's `ManagedSettlement` classification is the one in
  `batter-runledger`. Another adapter is trusted by `batter-core` and is not
  modelled.

## What this does not cover

- **The Rust code is not executed.** The model is a hand translation, tied to
  the code by the anchors and the coverage table. A change that keeps every
  anchored line but alters behavior elsewhere is not caught.
- **Multiple Tokio time domains.** The model uses a common timeline.
  Runledger samples requests and registry insertions on its captured runtime.
  The Rust regressions in `supervisor/driver/tests/stop_clock.rs` run the
  terminal harvest and an enclosing request on a second paused Tokio runtime.
- **Bounded history.** The model keeps every interruption instant. The
  64-entry rings, eviction accounting, `RuntimeCallbackHistory::UncertainBoundary`
  and panic-message truncation are not modelled. The code denies cleanup
  when an evicted window contains or could contain stop-time interruptions.
- **Paths that never reach a clean stop.** Initialization failure or
  interruption, a panicking stop closure or classifier, a failed coordinator
  join, and the `record_prior_interruption` panic precondition.
- **Other work.** Direct components that are not managed runtimes, finite
  process tasks, periodic scheduling beyond the support-admission flag, and
  how finalizers execute (order, deadlines, their own failures beyond
  succeed-or-fail).
- **Liveness and time budgets.** Nothing here shows shutdown finishes or how
  long a phase lasts.
- **After the report.** Late native settlement observed after the report is
  published.
- **Type-level guarantees.** Unforgeable witnesses and single-use cleanup
  permits are enforced by the compiler and the `compile_fail` doctests.
