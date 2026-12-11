# Changelog

Native `runlimit-*` packages in this workspace track `0.4.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

## Unreleased

**Changed:** Pre-commit `PostgreSQL` `55P03` (`lock_not_available`) lock timeouts
in `runlimit-postgres` now return `CheckError::DefinitelyNotConsumed(sqlx::Error)`
(with `ConsumptionStatus::NotConsumed`) and
`MaintenanceError::Database(sqlx::Error)` (with
`may_have_removed_rows() == false`) instead of `TimedOutBeforeCommit`, keeping
SQLSTATE `55P03` readable through `std::error::Error::source()` and returning a
reusable connection (`batter-ws11`). The public API remains source-compatible,
but code matching `TimedOutBeforeCommit` for lock waits behaves differently;
under pre-1.0 Cargo versioning (`0.4.0`), this is a minor bump (`0.5.0`) at the
next release.

Pre-import release history is available at the [original revision](IMPORT.md).
