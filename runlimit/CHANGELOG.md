# Changelog

Native `runlimit-*` packages in this workspace track `0.4.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

## Unreleased

**Changed:** `Decision`, `BatchDecision`, `attempts::AttemptAdmission`,
`attempts::AttemptCompletionResult`, `attempts::StagedAttemptCompletion` and
`runlimit_postgres::attempts::PgAttemptClaimResult` are `#[must_use]`, as are
`Decision::{permits_request, view}` and `BatchDecision::{permits_request, view}`.
A denial or stale completion is an `Ok` value, so
`limiter.check(&check).await?;` compiled without a warning and enforced nothing.
Code that relied on `?` alone now warns and fails under `-D warnings`; enforce
decisions with `Decision::admit`, `permits_request` or `view`, and match attempt
variants before proceeding or committing.

`runlimit-postgres` now calls `runlimit_gcra_admit` once after pinning the schema
and timeouts. Apply the new GCRA migration and grant the admission role
`EXECUTE` before updating clients. The function runs as the invoker and keeps
the existing column grants. Older clients can continue using the same tables.

A statement or client timeout during GCRA shard locking, evaluation or writes
reports `CheckPhase::PreflightingCounters`, including writes previously reported
as `UpdatingCounters`. The call and commit use the opening server timeouts
under the same client deadline. Pre-commit failures still report `NotConsumed`,
and a timeout after commit submission still reports `PossiblyConsumed`.

`runlimit-postgres` supports a shared, opt-in `PostgresAdmissionLimit`.
Exhaustive matches on `CheckError` must handle the new `Overloaded` variant,
which reports `NotConsumed`.

**Changed:** Pre-commit `PostgreSQL` `55P03` (`lock_not_available`) lock timeouts
in `runlimit-postgres` now return `CheckError::DefinitelyNotConsumed(sqlx::Error)`
(with `ConsumptionStatus::NotConsumed`) and
`MaintenanceError::Database(sqlx::Error)` (with
`may_have_removed_rows() == false`) instead of `TimedOutBeforeCommit`, keeping
SQLSTATE `55P03` readable through `std::error::Error::source()` and returning a
reusable connection (`batter-ws11`). This timeout change is source-compatible,
but code matching `TimedOutBeforeCommit` for lock waits behaves differently.
Under pre-1.0 Cargo versioning (`0.4.0`), this is a minor bump (`0.5.0`) at the
next release.

Pre-import release history is available at the [original revision](IMPORT.md).
