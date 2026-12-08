# Changelog

Native `runledger-*` packages in this workspace track `0.13.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

**Breaking:** `runledger_postgres::jobs::get_workflow_run_by_id` was removed.
Use `get_workflow_run_by_id_with_scope` with `WorkflowRunReadScope::Organization(id)`
for a tenant or `Global` for unowned runs. Select `Admin` only for an authorized
cross-scope read; a missing tenant ID is not authorization.

**Breaking:** Construct `JobFailureUpdate` with `code`, `message`, and a
`JobFailureUpdateKind`. `Retryable`, `Timeout`, and `LeaseExpired` require a positive
policy delay and accept an optional handler hint. Use `JobFailureRetry::new(delay_ms, hint)?`
at runtime or `JobFailureRetry::checked_new(delay_ms, hint).expect("positive delay")`
in a `const` or `static`. `Terminal` and `Panicked` take no timing. The database
still decides whether an attempt has retries left.

Pre-import release history is available at the [original revision](IMPORT.md).
