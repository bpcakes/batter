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

Job claims no longer wait for a workflow run that another transaction holds, such
as an open append, external completion or cancellation. They pass over that run's
due jobs and claim other work instead, even at a lower priority, so a long
transaction cannot stall a worker or deadlock with its claim. The passed-over jobs
stay `PENDING` with no attempt charged until a claim after that transaction ends.
Jobs that need an execution resource can still wait: one that shares its key with a
passed-over job stays behind that job, and a run with 1,024 or more due keyed jobs can
hold back other keyed jobs until the transaction ends.

Enqueuing a workflow whose idempotency key already exists no longer locks the
existing run. Two transactions that both enqueue and then append can no longer
deadlock, and an open one does not delay completion of the run's jobs. The
returned run is a snapshot: its status can change before your transaction commits.

Pre-import release history is available at the [original revision](IMPORT.md).
