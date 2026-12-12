# Changelog

Native `runledger-*` packages in this workspace track `0.13.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

Public API cuts record upgrade instructions directly in replacement rustdoc
(`Migration:`); pre-import upstream history remains at the imported revision in
[IMPORT.md](IMPORT.md), and workspace changes live in Git history until crates.io
publication.

## Unreleased

**Breaking:** `claim_jobs`, `claim_jobs_for_types`, `claim_prestart_jobs` and
`claim_prestart_jobs_for_types` changed their result from `Vec<JobQueueRecord>`
to `Vec<ClaimedJob>`. On a generation-trigger mismatch, a previously successful
claim now returns `job.claim_generation_not_advanced` and rolls back the batch.
A trigger that silently skips a required claim write now causes a rollback with
`job.claim_batch_mismatch`.
[Claim migration](runledger-postgres/src/jobs/types/claimed.rs)

A reaper pass that previously reported a deferral after a skipped or rewritten
retry deadline now returns `reaper.deferral_not_persisted`. The row-level warning
describes the processing failure. The detailed result reports committed deferrals.

**Breaking:** Previously successful worker operations can return the following
query error kinds. Recovery guidance lives on the corresponding APIs.

| Operation | Previous result | New result |
|---|---|---|
| Release after expiry | `Ok(())` | `JobUnstartedClaimReleaseNotApplicable` |
| Release after waiting for a resource or workflow lock | `Ok(())` | `PostgresLockNotAvailable` (`55P03`) |
| Retry or dead-letter after expiry during failure completion | `Ok(())` | `JobLeaseOwnerMismatch` |

See [prestart release](runledger-postgres/src/jobs/queue/release.rs),
[failure completion](runledger-postgres/src/jobs/queue/lifecycle/failure.rs),
and [worker release-refusal log text](runledger-runtime/src/worker.rs).
