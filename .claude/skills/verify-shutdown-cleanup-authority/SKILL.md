---
name: verify-shutdown-cleanup-authority
description: Check the TLA+ shutdown model when changing native interruption classification, process stop clocks, managed admission, wrapper collection, support shutdown or finalizer authority.
---

# Verify shutdown cleanup authority

Sync commit: `e6c900f154e984f1b6de747c13356d451037820f`

Run from the repository root. Add `--mutants` after changing the model and
`--deep` when changing clock comparisons or arithmetic.

```sh
bash .claude/skills/verify-shutdown-cleanup-authority/check.sh --deep --mutants
python3 .claude/skills/verify-shutdown-cleanup-authority/test_check.py
node --test .claude/skills/verify-shutdown-cleanup-authority/model/view.test.mjs
```

The checker needs Java 11 or later. Set `JAVA` to an executable or
`TLA2TOOLS_JAR` to a local TLC 1.7.4 jar. Relative jar paths start at the
invocation directory. Otherwise the checker verifies the pinned SHA-256 before
publishing the jar in the user cache.

## Read the result

- **Exit 0** means every enabled rule held at the selected bounds. With
  `--mutants`, TLC also found a counterexample for each deliberately broken
  variant and its expected rule.
- **Exit 1** identifies a violated invariant or a mutant that escaped its
  assigned rule. For a model violation, `last-failure.*/tlc.out` records the
  trace. The checker generates replay configurations with the original time
  bound and without symmetry. Use the one-runtime replay when it reproduces
  the violation, otherwise use the two-runtime replay. The pstack
  `/statechart` skill can render the trace with `model/view.mjs`.
- **Exit 2** identifies stale source anchors, a missing baseline rule or a tool
  failure. Check the named file and the saved TLC output when available.

## Model scope

The baseline explores two managed runtimes, instants 0 and 1, and an optional
cooperative support task. Deep mode adds instant 2. The invariants use separate
evidence for native interruptions, published settlement, and collected direct
joins. They check cleanup authority, early support closure, active-descendant
admission, frozen records, and shutdown outcome classification. See the
invariant definitions in [CleanupAuthority.tla](model/CleanupAuthority.tla)
and the enabled rules in [CleanupAuthority.cfg](model/CleanupAuthority.cfg).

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

Record executed checks and their limits in the owning Bead. Move the sync
commit to the commit containing the verified changes after confirming the
covered files and passing `--mutants`.
