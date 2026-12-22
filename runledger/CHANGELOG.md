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

**Breaking:** The worker now stores a fresh lease owner for every claim call:
`<worker_id>/<32 hex digits>`, where `<worker_id>` is `JobsConfig::worker_id` (no API
signature or schema migration changes). A late start or late unstarted-claim release
that arrives after its claim was released and the job was claimed again can no longer
run the handler, release the newer claim, or settle the job. The value, 33 characters
longer than the configured ID, appears in `JobContext::worker_id`, observer events,
worker and reaper logs/spans, `job_events` payloads, and the `worker_id` columns of
`job_queue`, `job_attempts`, and `job_execution_resource_claims`. Code or SQL that
attributes leases to a configured worker must strip a trailing `/<32 hex digits>`
suffix (for example, `rsplit_once('/')` with a 32-lowercase-hex check in Rust, or
`regexp_replace(worker_id, '/[0-9a-f]{32}$', '')` in PostgreSQL) rather than comparing
with the configured ID or using an unescaped SQL `LIKE` prefix; lease fences should
continue comparing the full stored owner. Do not use the raw per-claim `worker_id` as
a bounded metric label or indexed telemetry tag. Code that calls `claim_prestart_jobs`
or `claim_prestart_jobs_for_types` itself should pass a fresh `worker_id` for every
call.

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

**Changed:** A reaper no longer dead-letters a final attempt of a job type it has
no handler for as soon as the lease expires. That dropped the owner's
`on_dead_letter` without a log line. The job now stays `LEASED`, so a reaper that
has the handler can settle it and run the hook. Once the lease has been expired
for 10 minutes, any reaper becomes eligible to settle it; a reaper without the
handler logs that the hook will not run, while a reaper with the handler still
runs it. If settling fails, for example because another transaction holds the
workflow run, the 10 minutes start again.
Expired leases with attempts left, and claims that never started, are still
released by any reaper at once.

- One registry in every process: nothing changes, except while a deploy adds or
  removes a type.
- Several registries: each reaper settles the final attempts of its own types.
  Reapers of an older release keep dropping hooks until they are gone.
- Reaper-only supervisor: register every handler, even with `disable_worker()`.
  With an empty registry each final attempt settles 10 minutes late, without a hook.
- `disable_reaper()`: keep a reaper in another supervisor that registers the same
  types, or they get the same delay and no hook.
- A waiting job also keeps its execution resource and its workflow step, so work
  that needs either waits with it.
- A test that runs a reaper with an empty registry on a recently expired final
  attempt no longer sees `DEAD_LETTERED`. Register the handler, or expire the lease
  by more than 10 minutes.

`reap_expired_leases`, `reap_expired_leases_with_terminal_records` and
`reap_expired_leases_with_diagnostics` keep the same unfiltered lease selection,
while sharing the expired execution-resource cleanup change that skips
still-leased jobs before its batch limit. The new `reap_expired_leases_for_types`
takes the handled types and the waiting time.
`on_dead_letter` is now documented as best effort and at most once.

Job claims no longer wait for a workflow run that another transaction holds, such
as an open append, external completion or cancellation. They pass over that run's
due jobs and claim other work instead, even at a lower priority, so a long
transaction cannot stall a worker or deadlock with its claim. Skipping a job does
not change its state or charge an attempt; if it is still `PENDING` when the
holding transaction ends, a later claim picks it up. Keyed jobs that need an
execution resource can still be deferred without blocking the claim: one sharing
its key with a higher-ranked passed-over job eligible for the same worker stays
behind that job, and held runs filling the resource-head window (at least 1,024
due keyed jobs across held runs) can defer other keyed jobs until those
transactions end.

Enqueuing a workflow whose idempotency key already exists no longer locks the
existing run or waits behind open updates to it. Two transactions that both
enqueue and then append can no longer deadlock, and an open duplicate enqueue
does not delay completion of the run's jobs. The returned run is a snapshot: its
status can change before your transaction commits.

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
