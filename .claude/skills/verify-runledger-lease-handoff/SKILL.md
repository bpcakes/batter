---
name: verify-runledger-lease-handoff
description: Verify changes to Runledger job claims, worker lease fencing, reaper deferral and coordination cleanup with bounded TLA+ scenarios and PostgreSQL 18 tests.
---

# Verify the Runledger lease handoff

From the workspace root, run the model and the persisted-row harness before and after a handoff change. The harness and native integration tests require Docker.

```sh
runledger/runledger-postgres/verification/lease_handoff/check.sh
cargo test --locked -p runledger-postgres --test lease_row_shapes -- --ignored --nocapture
```

The model runner uses mise for pinned Java and TLC. Set `TLA2TOOLS` and `JAVA` to use local copies. Pass a configuration name to rerun one scenario. The runner prints the directory containing the TLC traces.

## Trace the change

- Follow a returned claim from its creation to every worker statement that accepts it. Include a same-worker reclaim that repeats the run and attempt. Compare each identity in a batch with its own persisted row, using distinct seeded generations.
- Mark the transaction and row-lock boundaries. Check authority at the locking lookup and at the write with the clock advanced between them. Trace every trigger, attempt update, event and worker diagnostic reached on success, refusal, timeout or rollback. Use a held-row PostgreSQL test for lock behavior.
- For reaping, distinguish worker expiry, job execution schedule and the reaper's promised retry. Check unreadable expiries, a malformed row beside a healthy row, and passes both before and after the retry is due. Derive the obligation to inspect a row independently of the SQL selector and its ordering.
- Follow the committed lease batch through both coordination cleanups and back to the next claimant. Exercise a batch of one with the oldest reservation still protected and a later reservation due for release. Assert which job can subsequently acquire each key.
- For schema changes, exercise a fresh installation, an ordered upgrade with a build in progress, and the supported expand-only schema. Verify privileges on an already provisioned exact role. Exercise documented trigger recovery by deferring, reaping and reclaiming a lease.

## Interpret the results

`verification/lease_handoff/LeaseHandoff.tla` in the PostgreSQL crate models worker statements, lock ownership, clock ticks and reaper passes within each configuration's bounds. The row decoder is abstract. Transaction lock timeouts, trigger effects, coordination cleanup and mixed-version deployments need live tests.

`expected.tsv` records either a pass or the invariant, last action and length of a shortest counterexample. Compare an isolated configuration with one that removes only the check under investigation. A coupled switch or an earlier failure can hide the interleaving being tested. Replay any unexpected trace against the actual statements and their lock scopes.

The row-shape harness checks raw queue, attempt, event and dead-letter state as well as public results. A healthy batch companion must progress. A rejected row must retain its state and produce its required diagnostic. A reported reaper deferral may update its retry deadline and update time. An ineligible row must remain intact. A schema rejection counts only when the expected constraint rejected the seed.

A successful run reproduces the checked-in baselines. Investigate every new or fixed cell in `tests/lease_row_shapes/known_violations.txt` and every changed TLC outcome. Add an independent regression for an uncovered failure. Change the expectation only after demonstrating the behavior that changed. Record the reviewed revision, whether local edits were included, and the observed results in the owning Bead.
