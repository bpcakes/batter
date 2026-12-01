# Changelog

Native `runledger-*` packages in this workspace track `0.13.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

Public API cuts record upgrade instructions directly in replacement rustdoc
(`Migration:`); pre-import upstream history remains at the imported revision in
[IMPORT.md](IMPORT.md), and workspace changes live in Git history until crates.io
publication.

## Unreleased

**Breaking:** `claim_jobs`, `claim_jobs_for_types`, `claim_prestart_jobs` and
`claim_prestart_jobs_for_types` now return `Vec<ClaimedJob>`. For any of these
calls, replace `let records: Vec<JobQueueRecord> = claims;` with
`let records: Vec<_> = claims.into_iter().map(ClaimedJob::into_record).collect();`
when consuming records. Workers should retain each claim and pass
`claimed.identity()` to lifecycle writes.

**Breaking:** Callers of `release_unstarted_job_claim` can observe two new
outcomes where a prestart release could previously return `Ok(())`. Match
`QueryError::kind()` on an acknowledged rollback.

| Previously successful release | New outcome and handling |
|---|---|
| The exact unstarted claim expired before release. | `Some(QueryErrorKind::JobUnstartedClaimReleaseNotApplicable)`. End this worker's release attempt. The reaper can recover an expired lease. |
| The live claim waited for a resource lock held longer than five seconds. | `Some(QueryErrorKind::PostgresLockNotAvailable)` (SQLSTATE `55P03`). Treat this as contention. Any later authorized release must recheck the same identity. |

Worker log matchers for running-progress failure and shutdown refusal should
match `Unstarted claim release did not apply.` The warning no longer predicts
that another worker will continue the job.
