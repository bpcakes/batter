---
name: verify-shutdown-cleanup-authority
description: Check the TLA+ shutdown model when changing native interruption classification, process stop clocks, managed admission, wrapper collection, support shutdown or finalizer authority.
---

# Verify shutdown cleanup authority

Sync commit: `cb99ce9453637c6b0d9fb01263fa457d61affdc9`

Run from the checkout or extracted source ZIP. The ZIP supports the same
source-anchor and model checks. The sync-commit comparison requires Git
history. The default takes about two minutes, so run it on every change in scope.

```sh
bash .claude/skills/verify-shutdown-cleanup-authority/check.sh
python3 .claude/skills/verify-shutdown-cleanup-authority/test_check.py
node --test .claude/skills/verify-shutdown-cleanup-authority/model/view.test.mjs
```

| Option | What it adds | When |
|---|---|---|
| none | One runtime, then two runtimes of which one is a quiet peer; instants 0 and 1 | Every change in scope |
| `--anchors` | Baseline rules, source anchors, and sync-commit check without Java or TLC | Script verification gates |
| `--mutants` | Each deliberately broken variant against those two checks | After changing the model |
| `--deep` | Those two checks with instant 2 | After changing clock comparisons or arithmetic |
| `--full` | Two unrestricted runtimes; instants 0 and 1 | Before moving the sync commit |

The checker needs Java 11 or later. Set `JAVA` to an executable or
`TLA2TOOLS_JAR` to a local TLC 1.7.4 jar. Relative jar paths start at the
invocation directory. Otherwise the checker verifies the pinned SHA-256 before
publishing the jar in the user cache.

## Read the result

- **Exit 0** means every enabled rule held in each exploration that ran. A
  `skip` line names the unrestricted exploration when `--full` was not given.
  With `--mutants`, TLC also found a counterexample for each deliberately
  broken variant and its expected rule.
- **Exit 1** identifies a violated invariant or a mutant that escaped its
  assigned rule. For a model violation, `last-failure.*/tlc.out` records the
  trace and `last-failure.*/Trace.cfg` replays the exploration that found it.
  The one-runtime check runs first, so a violation it reports is the shortest
  to read. The pstack `/statechart` skill can render the trace with
  `model/view.mjs`.
- **Exit 2** identifies stale source anchors, a missing baseline rule or a tool
  failure. Check the named file and the saved TLC output when available.

## Model scope

The model has managed runtimes, instants, and an optional cooperative support
task. The invariants use separate evidence for native interruptions, published
settlement, and collected direct joins. They check cleanup authority, early
support closure, active-descendant admission, frozen records, and shutdown
outcome classification. See the invariant definitions in
[CleanupAuthority.tla](model/CleanupAuthority.tla) and the enabled rules in
[CleanupAuthority.cfg](model/CleanupAuthority.cfg).

Two unrestricted runtimes take about an hour to explore, so the default
explores two smaller shapes of the same model:

- **One runtime.** Every behavior of a single runtime and the supervisor.
- **Two runtimes, one a quiet peer.** The first runtime is unrestricted. The
  quiet peer (`QuietStep` in the model) has choices removed and none added:
  none of its callbacks is interrupted, it stops cleanly, and it takes its
  steps from waking to publishing its stop time, and from reporting to
  publishing its settlement, without anything in between. It can still begin
  stopping on its own, tell the supervisor late, finish late or never, and
  have its wrapper aborted.

Both shapes are subsets of the unrestricted model, so a rule they break is
broken there too. Only `--full` covers behaviors in which both runtimes have
interrupted callbacks or fail, or in which other steps fall inside a peer's
two runs of steps.

The model assumes a live runtime, a common monotonic clock and the caller’s
callback-ownership promise. Rust regressions cover cross-runtime clock binding,
bounded history, panic diagnostics and waiter destruction. The model checks
cleanup decisions. Finalizer execution, wall-clock budgets, arbitrary detached
work and settlement after report publication are outside its bounds.

## Maintain the correspondence

[anchors.tsv](anchors.tsv) maps code observations to model actions. Compare
the code at each changed boundary with the TLA+ action, including lock
boundaries and which observations can interleave. For a behavior change,
repair the action, its anchors and its mutant control together. For a
counterexample, replay the sequence against those code boundaries to determine
whether the implementation or model needs repair. Keep consumer contracts in
the owning public Rust items.

A new per-runtime action belongs in `RuntimeStep`, and in `QuietStep` unless
it is a choice the quiet peer gives up. A new intermediate driver or native
state belongs in `MidSequence` when a quiet peer should pass through it
without interleaving.

Record executed checks and their limits in the owning Bead. Move the sync
commit to the commit containing the verified changes after confirming the
covered files and passing `--mutants` and `--full`.
