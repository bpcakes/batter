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

Catalog sync and operator pauses:

- `JobCatalog::sync_definitions` and `sync_definitions_exact` no longer lock
  definitions that already match. A starting process does not wait for an open
  transaction that has enqueued a job, and does not hold up other enqueues behind
  it. A changed definition still waits.
- An active catalog schedule whose stored job definition is disabled is stored
  inactive instead of failing `sync_schedules`. Deactivating every active
  schedule for a definition and then disabling that definition is now a pause
  that survives restarts, except with `sync_definitions_exact`, which re-enables
  the definition. To resume, re-enable the definition, then sync again or call
  `set_job_schedule_active` (an overdue paused schedule fires once on resume;
  call `set_job_schedule_next_fire_at` first to skip it). Each sync logs one
  warning per active schedule kept inactive this way and lists it in
  `disabled_definition_schedule_names`. Direct callers of
  `sync_catalog_job_schedules_tx` get the list but no warning.
- Changing the cron of an existing schedule (via catalog sync or
  `upsert_job_schedule` / `upsert_job_schedule_tx`) no longer fires it at once.
  A `next_fire_at` still in the future is applied; otherwise the schedule moves
  to the next occurrence of the new cron. Without such a `next_fire_at`, a run
  of an active schedule that remains active and is already due still fires once,
  but one still waiting out its jitter is replaced. To run it at once, call
  `set_job_schedule_next_fire_at` after the change. New schedules are unaffected.

Pre-import release history is available at the [original revision](IMPORT.md).
