# Changelog

Native `runledger-*` packages in this workspace track `0.13.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

**Breaking:** `QueryErrorKind` gains `JobInvalidJson` (`job.invalid_json`). Enqueue,
intent, workflow, checkpoint and output writes reject JSON that contains U+0000 or more
than 127 nested levels, the most the library can read back. A handler that returns such
a checkpoint or output dead-letters after one run, and U+0000 in a failure message is
stored as U+FFFD. Before, U+0000 repeated the handler until its attempts ran out, and
one deeper row failed every claim or reap that included it. The limit covers a whole
workflow request, leaving 126 levels for workflow run metadata and 124 levels for a step
payload (including payload updates). Rows already stored are not repaired. `f64::MAX`
and `f64::MIN`, which blocked claims the same way, can now be read back; this enables
the `float_roundtrip` feature of `serde_json`. Because `float_roundtrip` rounds some
multi-digit decimals differently from the default parser, rolling upgrades that compare
idempotent `jsonb` snapshots across old and new builds can see a conflict on affected
floats.

Workers repeat a completion or heartbeat that rolled back for a passing cause: no
connection, a lock, statement, transaction or idle-in-transaction timeout, a deadlock, a
serialization failure or a terminated session. A completion repeats until its lease can
no longer be held, a heartbeat within its existing budget of one third of the lease.
Before, one such error discarded a finished result or aborted a running job. An
unconfirmed commit is never repeated. `on_job_completion_persist_failed` now fires only
when the worker gives up, and while the database is unreachable a stopping worker can
use its whole graceful allowance and report `GracefulTimeout`.

**Breaking:** Workflow mutations take an explicit `WorkflowRunMutationScope`
instead of `organization_id: Option<Uuid>`, where `None` matched runs of every
organization. This changes `cancel_workflow_run_tx`,
`list_workflow_step_keys_for_update_tx`,
`update_workflow_step_and_pending_job_payload_tx`,
`CompleteExternalWorkflowStepInput` and `AppendWorkflowStepsInput` (field
`organization_id` is now `scope`). Pass `Organization(id)` for a tenant or
`Global` for unowned runs. `WorkflowRunMutationScope::exact(organization_id)`
converts a stored workflow-run owner (`WorkflowRunDbRecord::organization_id`) or
authenticated tenant (use `JobContext::organization_id` only when the step does
not override its run's organization), with `None` selecting only unowned runs.
Select `Admin` only for an authorized cross-tenant operation. A run outside the
scope behaves like a missing run: `workflow.run_not_found` for cancel, append,
and list-locked-keys, `workflow.external_step_not_found` for external completion,
and `Ok(false)` for `update_workflow_step_and_pending_job_payload_tx`.

**Breaking:** Removed ten deprecated APIs. Update callers as follows.

| Removed | Replacement |
|---|---|
| `JobFailure::retry_after` | `retry_not_before_delay` |
| `JobFailure::retry_at` | `retry_not_before` |
| `WorkflowRunRecord` | `WorkflowRunDbRecord` |
| `WorkflowStepRecord` | `WorkflowStepDbRecord` |
| `migrate` | `migrate_after_idempotency_cutover` |
| `ensure_schema_compatible` | `ensure_schema_compatible_after_idempotency_cutover` |
| `JobCatalog::job` | `handler` |
| `JobCatalog::try_job` | `try_handler` |
| `JobCatalog::job_with_definition_overrides` | `handler_with_definition_overrides` |
| `JobCatalog::try_job_with_definition_overrides` | `try_handler_with_definition_overrides` |

Drop the first job-type argument from catalog registrations. The handler supplies
the job type. The schema check now returns a `SchemaCompatibilitySnapshot` on
success. Use `.await.map(|_| ())` if your wrapper still returns `Result<(), _>`.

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
