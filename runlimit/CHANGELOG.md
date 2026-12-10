# Changelog

Native `runlimit-*` packages in this workspace track `0.4.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

## Unreleased

`runlimit-postgres` supports a shared, opt-in `PostgresAdmissionLimit`. Exhaustive matches on `CheckError` must handle the new `Overloaded` variant, which reports `NotConsumed`.

Pre-import release history is available at the [original revision](IMPORT.md).
