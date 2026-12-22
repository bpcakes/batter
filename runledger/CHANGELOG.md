# Changelog

Native `runledger-*` packages in this workspace track `0.13.0` alongside the
Batter workspace ([IMPORT.md](IMPORT.md)).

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

**Changed:** Workers no longer sleep out `poll_interval` while follow-on work is
due. A worker claims again right after a non-empty claim, and a finished job ends
the wait after an empty one. `continue_now` slices, jobs that share an execution
resource and workflow successors now run as fast as they finish instead of about
once per poll interval. Use `continue_after(delay)` where that pause was intended.
A worker makes at most two claims per claimed job task plus one per poll interval.
A failed claim still waits the whole interval. A worker with a backlog on one
execution resource now takes the key again as soon as its job exits, so another
worker may wait until that backlog drains. Register job types that share a key in
the same worker, where priority decides.

**Changed:** Worker, reaper, scheduler and intent-promoter failure logs have a
`cause` field with the redacted error code and SQLSTATE (`release_cause` for a
claim release that also failed; reaper deferred-row warnings already emit
`error_code` and `error_sqlstate`). `JobCompletionPersistFailedEvent::error` ends
in `; sqlstate=XXXXX` when PostgreSQL reported one, and
`ReapExpiredLeaseCleanupError::error` holds the redacted cause instead of the
error text.

Pre-import release history is available at the [original revision](IMPORT.md).
