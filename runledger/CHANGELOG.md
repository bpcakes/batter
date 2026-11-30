# Changelog

All notable changes to this workspace are documented here.

## [Unreleased]

[Compare changes](https://github.com/bpcakes/batter/compare/runledger-v0.13.0...HEAD)

### Each job claim has its own identity

Releasing a claim before it starts lowers its attempt. If the same worker then
claimed the job again, both claims had the same job, run, attempt and worker, so
a stale task could renew or settle the new claim (`batter-grnu.10`).
`JOBS_WORKER_ID` can make a worker ID stable across restarts.

Migration `202611300001_job_claim_generation` adds
`job_queue.claim_generation`. A trigger advances it on every claim, including
claims by older binaries, and nothing resets it. Every lifecycle write compares
it. Follow the
[claim generation rollout](docs/downstream-agent-guide.md#claim-generation-rollout):
**the problem is fixed only after every older process has stopped.**

**Breaking:** `claim_jobs`, `claim_jobs_for_types`, `claim_prestart_jobs` and
`claim_prestart_jobs_for_types` return `Vec<ClaimedJob>` instead of
`Vec<JobQueueRecord>`. `ClaimedJob` dereferences to `JobQueueRecord`, so reads
are unchanged. It has no mutable access to the record. Use `into_record()` for
an owned `JobQueueRecord`, which discards the claim's identity. No read API
returns an identity or the generation.

**Breaking:** `JobLeaseIdentity::new` is removed. `ClaimedJob::identity` is the
only way to get one. Its public fields are now the methods `job_id()`,
`run_number()`, `attempt()` and `worker_id()`.

```rust,ignore
// Before
let job: JobQueueRecord = claim_prestart_jobs(&pool, worker_id, 30, 1).await?.remove(0);
let lease = JobLeaseIdentity::new(job.id, job.run_number, job.attempt(), worker_id);
let attempt = lease.attempt;

// After
let job: ClaimedJob = claim_prestart_jobs(&pool, worker_id, 30, 1).await?.remove(0);
let lease = job.identity();
let attempt = lease.attempt();
```

**Breaking:** the ten lifecycle functions that took the job, run, attempt and
worker separately are removed, because those four values cannot tell two claims
apart. Add `_for_lease` to each name and pass the claim's identity:
`heartbeat_job`, `mark_job_running`, `update_job_ordinary_progress`, the
deprecated `update_job_progress`, `complete_job_success`,
`complete_job_failure`, `complete_job_continuation`, and the
`_with_outcome` form of each completion.

```rust,ignore
// Before
heartbeat_job(&pool, job.id, job.run_number, job.attempt(), worker_id, 30).await?;
mark_job_running(&pool, job.id, job.run_number, job.attempt(), worker_id, &running).await?;
update_job_ordinary_progress(
    &pool, job.id, job.run_number, job.attempt(), worker_id, &progress,
).await?;
update_job_progress(
    &pool, job.id, job.run_number, job.attempt(), worker_id, &stage_progress,
).await?;
complete_job_success(
    &pool, job.id, job.run_number, job.attempt(), worker_id, Some(&completion),
).await?;
let outcome = complete_job_success_with_outcome(
    &pool, job.id, job.run_number, job.attempt(), worker_id, Some(&completion),
).await?;
complete_job_failure(
    &pool, job.id, job.run_number, job.attempt(), worker_id, &failure,
).await?;
let outcome = complete_job_failure_with_outcome(
    &pool, job.id, job.run_number, job.attempt(), worker_id, &failure,
).await?;
complete_job_continuation(
    &pool, job.id, job.run_number, job.attempt(), worker_id, &continuation,
).await?;
let outcome = complete_job_continuation_with_outcome(
    &pool, job.id, job.run_number, job.attempt(), worker_id, &continuation,
).await?;

// After
let lease = job.identity();
heartbeat_job_for_lease(&pool, lease, 30).await?;
mark_job_running_for_lease(&pool, lease, &running).await?;
update_job_ordinary_progress_for_lease(&pool, lease, &progress).await?;
update_job_progress_for_lease(&pool, lease, &stage_progress).await?; // deprecated
complete_job_success_for_lease(&pool, lease, Some(&completion)).await?;
let outcome =
    complete_job_success_with_outcome_for_lease(&pool, lease, Some(&completion)).await?;
complete_job_failure_for_lease(&pool, lease, &failure).await?;
let outcome = complete_job_failure_with_outcome_for_lease(&pool, lease, &failure).await?;
complete_job_continuation_for_lease(&pool, lease, &continuation).await?;
let outcome =
    complete_job_continuation_with_outcome_for_lease(&pool, lease, &continuation).await?;
```

**Breaking:** a job handler cannot write progress from its `JobContext`, which
carries no identity. Implement `JobExecutionHandler`, register it with
`into_job_handler()`, and call `persist_progress`. It uses the running claim's
lease, and the worker stops a handler whose write finds the lease lost.

```rust,ignore
// Before
#[async_trait]
impl JobHandler for Import {
    fn job_type(&self) -> JobType<'static> { JobType::new("jobs.import") }

    async fn execute(
        &self, context: JobContext, _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        update_job_ordinary_progress(
            &self.pool, context.job_id, context.run_number, context.attempt,
            &context.worker_id,
            &JobOrdinaryProgressUpdate {
                progress_done: Some(1), progress_total: Some(2), checkpoint: None,
            },
        )
        .await
        .map_err(|_| JobFailure::retryable("import.progress", "Progress failed."))?;
        Ok(JobCompletion::success())
    }
}
let catalog = JobCatalog::new().handler(Import { pool });

// After
#[async_trait]
impl JobExecutionHandler for Import {
    fn job_type(&self) -> JobType<'static> { JobType::new("jobs.import") }

    async fn execute(
        &self, execution: JobExecution<'_>, _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        execution
            .persist_progress(JobExecutionUpdate {
                progress_done: Some(1), progress_total: Some(2), checkpoint: None,
            })
            .await?;
        Ok(JobCompletion::success())
    }
}
let catalog = JobCatalog::new().handler(Import.into_job_handler());
```

**Breaking:** a test cannot build an identity by hand. Claim a job and use that
claim's identity. The facade does not expose `jobs::test_support`.

```rust,ignore
// Before
let lease = JobLeaseIdentity::new(job_id, 1, 1, "test-worker");

// After: enqueue the job first.
let claimed = claim_prestart_jobs(&pool, "test-worker", 30, 1).await?.remove(0);
assert_eq!(claimed.id, job_id);
let lease = claimed.identity();
```

**Breaking:** startup fails in two new cases. Without migration `202611300001`,
the read-only check returns `SchemaCompatibilityError::Incompatible`, as for any
other missing bundled migration. If the trigger is missing, disabled or
miswired, both `ensure_schema_compatible_after_idempotency_cutover` and
`migrate_after_idempotency_cutover` return the new
`SchemaCompatibilityError::JobStatusTriggerInvalid { problems }`, which lists
each `JobStatusTriggerProblem`. Its message starts with
`Runledger claim-generation trigger job_queue.trg_job_queue_status_transition`.
Neither check inspects the trigger function's body.

```rust,ignore
// Before: accepted with the trigger disabled, because it did not exist.
ensure_schema_compatible_after_idempotency_cutover(&database).await?;

// After
match ensure_schema_compatible_after_idempotency_cutover(&database).await {
    Err(SchemaCompatibilityError::JobStatusTriggerInvalid { problems }) => {
        // Restore the trigger from migration 202611300001 before starting.
    }
    other => {
        other?;
    }
}
```

**Breaking:** the worker role also needs `SELECT (claim_generation)` on
`job_queue`. `RunledgerOperation::DirectJobExecution` includes it. Apply the new
grants before deploying, or worker queries fail with SQLSTATE `42501`. No
operation grants `UPDATE` on the column, and the trigger does not need it.

```sql
-- Before: worker grants did not include the column.
-- After:
GRANT SELECT (claim_generation) ON TABLE jobs.job_queue TO jobs_service;
```

Behind `test-support`, `jobs::test_support` adds `job_lease_identity` and
`edit_claimed_job` for states a real claim cannot produce. Other tests should
use the identity of a real claim.

### Exhaustive job lease state, reaper attempt execution and candidate classification

**Breaking:** `runledger_postgres::jobs::JobQueueRecord` replaces its eight
independent lease and lifecycle fields (`status`, `attempt`, `next_run_at`,
`lease_expires_at`, `last_heartbeat_at`, `worker_id`, `started_at`,
`finished_at`) with one exhaustive `pub lease: JobLeaseState` field and
delegating accessors (`batter-grnu.1`). `JobLeaseState`, `JobLeaseOwner`,
`JobAttemptNumber`, `JobPriorAttempt`, `CanceledJobLease`,
`JobLeaseDecodeError`, and `JobLeaseTimestampField` are exported from
`runledger_postgres` / `runledger_postgres::jobs` and
`runledger_postgres::prelude`.

Each variant carries only the columns valid for that status, with validated
non-blank `JobLeaseOwner` and positive `JobAttemptNumber` field types so
invalid lease values cannot be constructed in public Rust code either:
scheduling `next_run_at` exists only on `Pending`; active `owner`, `expiry`,
and `heartbeat` exist only on `Leased`; `finished_at` exists only on terminal
states; and cancellation quiescence (`quiescence_until`) exists only on
`Canceled` via `CanceledJobLease::Leased`.

```rust,ignore
// Before
assert_eq!(record.status, JobStatus::Leased);
let worker = record.worker_id.as_deref();
let expiry = record.lease_expires_at;
let attempt = record.attempt;
let scheduled_for: DateTime<Utc> = record.next_run_at;

// After (accessors)
assert_eq!(record.status(), JobStatus::Leased);
let worker = record.owner();
let expiry = record.lease_expiry(); // or record.quiescence_until() for Canceled
let attempt = record.attempt();
// next_run_at() returns Option<DateTime<Utc>> and is Some only for Pending rows.
if let Some(scheduled_for) = record.next_run_at() {
    /* use pending schedule timestamp */
}

// After (exhaustive match)
match &record.lease {
    JobLeaseState::Pending { next_run_at, prior_attempt } => {
        /* next_run_at is DateTime<Utc> only when Pending */
    }
    JobLeaseState::Leased { owner, expiry, heartbeat, started_at, attempt } => {
        let _owner: &str = owner.as_str();
        let _attempt: i32 = attempt.get();
    }
    JobLeaseState::Succeeded { attempt, started_at, finished_at } => {
        let _attempt: i32 = attempt.get();
    }
    JobLeaseState::DeadLettered { attempt, started_at, finished_at } => {
        let _attempt: i32 = attempt.get();
    }
    JobLeaseState::Canceled { finished_at, canceled_lease } => { /* ... */ }
}
```

**Breaking:** Every `job_queue` lease reader (`JobQueueRow`, the lease reaper,
pre-update `PENDING` claim validation, cancellation pre-update validation,
direct payload UUID-array mutation, and pre-update unstarted-claim release
classification) now decodes through one exhaustive `JobLeaseState` decoder
backed by range-checked PostgreSQL `TIMESTAMPTZ` decoding so out-of-range
values (such as `-infinity`, `infinity`, or years beyond `chrono::DateTime<Utc>`)
and contradictory persisted rows (such as a `LEASED` row missing `worker_id`,
`lease_expires_at`, or `last_heartbeat_at`, a `PENDING` row carrying a lease
owner/expiry/`finished_at`, a leased reaper or release row missing its
`job_attempts` row, or a `WORKER_PRESTART` attempt lacking
`execution_started_persisted_at` alongside a legacy `STAGE_CHANGED(running)`
event) fail with `QueryErrorCategory::Internal`, code
`"job.invalid_persisted_lease_state"`, and a typed `JobLeaseDecodeError`
(including `JobLeaseDecodeError::TimestampOutOfRange { field: JobLeaseTimestampField }`)
reachable through `QueryError::lease_decode_error()`. In
`reap_expired_leases_with_diagnostics`, per-row decode and row-processing
failures are isolated and deferred via `job_queue.next_run_at`—never extending
`lease_expires_at`, so expired worker identities remain strictly fenced—onto
`ReapExpiredLeaseDeferredError` (with `lease_decode_error: Option<JobLeaseDecodeError>`)
so healthy leases in the same batch and post-commit coordination cleanup still
commit. In `claim_jobs`, `claim_jobs_for_types`, `claim_prestart_jobs`, and
`claim_prestart_jobs_for_types`, blank/whitespace-only `worker_id` inputs are
rejected upfront with `QueryErrorCategory::Validation`
(`"job.invalid_worker_id"`), malformed `PENDING` candidates are identified and
logged without consuming claim slots or mutating them, and locked healthy
candidates are decoded before `UPDATE job_queue SET status = 'LEASED'`.
Operators upgrading queues that could contain pre-cutover whitespace-only
`worker_id` leases (such as `"\t"` accepted by PostgreSQL's space-only `trim()`)
must follow the staged rollout and PostgreSQL 18 gate in the
[strict job lease owner cutover runbook](docs/downstream-agent-guide.md#strict-job-lease-owner-cutover-runbook)
before enabling strict readers.

**Breaking:** `runledger_postgres::jobs::ReapedLeaseRecord::worker_id` changes
from `Option<String>` to validated `JobLeaseOwner`, and the `test-support`
fixture helpers `reaped_lease_record` and
`reaped_lease_record_with_checkpoint` take `worker_id: JobLeaseOwner`.
`runledger-runtime` removes the `"unknown-worker"` observer sentinel and the
missing-owner terminal-hook skip branch.

```rust,ignore
// Before
let owner = reaped.worker_id.as_deref().unwrap_or("unknown-worker");
let fixture = reaped_lease_record(
    job_id, job_type, None, 1, 1, 3, Some("worker-1".to_owned()), false, disposition,
);

// After
use runledger_postgres::jobs::JobLeaseOwner;

let owner: &str = reaped.worker_id.as_str();
let fixture = reaped_lease_record(
    job_id,
    job_type,
    None,
    1,
    1,
    3,
    JobLeaseOwner::new("worker-1").expect("valid owner"),
    false,
    disposition,
);
```

Compare-and-requeue (`admin/recovery.rs`) and compare-and-replay (`replay.rs`)
now evaluate one shared SQL `CASE` classification decoded into exhaustive enums
with lock-path witnesses, replace unbounded lock/classification retries with a
bounded retry limit returning `QueryErrorCategory::Conflict`
(`"job.compare_and_requeue_retry_exhausted"` /
`"job.compare_and_replay_retry_exhausted"`), use a keyless replay enqueue input
type, and remove all `debug_assert!` guards on those paths.

### PostgreSQL session timeouts

**Breaking:** `runledger_postgres::PgSessionProfile::new` now takes a validated
`PgSessionTimeouts` as its fourth argument. Both types are available at the
crate root and in `runledger_postgres::prelude`.

The five-argument constructor used to inherit the idle-in-transaction and total
transaction limits from PostgreSQL. Pass the values you want to keep. For
example, if both inherited limits were disabled, keep the statement and lock
limits and set only the two transaction limits to zero.

```rust,ignore
// Before
let profile = PgSessionProfile::new(login, role, vec![schema], statement, lock)?;

// After
use runledger_postgres::PgSessionTimeouts;
use std::time::Duration;
let timeouts = PgSessionTimeouts::new(statement, lock, Duration::ZERO, Duration::ZERO)?;
let profile = PgSessionProfile::new(login, role, vec![schema], timeouts)?;
```

For the removed seven-argument `PgSessionProfile::with_timeouts`, pass the
same four durations to `PgSessionTimeouts::new` in the same order.

```rust,ignore
// Before
let profile = PgSessionProfile::with_timeouts(
    login, role, vec![schema], statement, lock, idle, total,
)?;

// After
let timeouts = PgSessionTimeouts::new(statement, lock, idle, total)?;
let profile = PgSessionProfile::new(login, role, vec![schema], timeouts)?;
```

Use `PgSessionTimeouts::disabled()` only to override **all four** settings with
`0ms`, including the statement and lock limits.

**Breaking:** `runledger-tui` and the database-backed examples in
`runledger-postgres` and `runledger-runtime` now set a 10s idle-in-transaction
limit and a 60s total transaction limit. These replace the PostgreSQL startup,
role or database values, including stricter limits.

```sh
# Before, with both limits disabled, a multi-statement startup schema check
# could succeed even if its transaction took longer than 60s.
runledger-tui --database-url "$DATABASE_URL"
cargo run -p runledger-postgres --example enqueue_job
cargo run -p runledger-runtime --example worker_binary

# After, PostgreSQL can end the same transaction at 60s, before the TUI opens,
# the example enqueues a job or the worker starts.
runledger-tui --database-url "$DATABASE_URL"
cargo run -p runledger-postgres --example enqueue_job
cargo run -p runledger-runtime --example worker_binary
```

PostgreSQL's English server log reports `terminating connection due to
idle-in-transaction timeout` or `terminating connection due to transaction
timeout`, depending on which limit ended the session.

### Workflow completion lock order

Workflow job completion, external completion, append, step-key listing for
update and cancellation now take the workflow-run row `FOR UPDATE` before any
workflow-step row (`batter-70qx.2`). Two deadlocks are fixed:

- Two branches of one run completing together each took the run row
  `FOR SHARE` while releasing a dependent and then both requested
  `FOR UPDATE` for status recompute. PostgreSQL aborted one completion; the
  worker left its lease for the reaper, which re-ran or dead-lettered a job
  whose handler had already succeeded.
- A dependent declared before its prerequisite has the smaller step id. Job
  completion held the prerequisite step and waited on the dependent while
  external completion, append or cancellation held the dependent in step-id
  order and waited on the prerequisite.

Completions in one run now serialize at the run row. Job completion takes the
shared release lock before it locks the step, so completing a job whose step is
already terminal can wait behind an in-progress cancellation, bounded by the
existing five-second release-lock cap. No public API, schema or persisted data
changes. During a rolling upgrade, old processes lock a step before its run and
new ones lock the run first, so the two versions can still deadlock each other
on one run. PostgreSQL aborts one transaction and the old consequences apply
until every workflow writer runs this version; upgrade workers and API
processes together where that matters.

The lease reaper also prepares every associated workflow run before mutating
any batch row (`batter-70qx.11`). Otherwise an early retry or unstarted release
could retain a step lock before a later terminal row requested the run lock.
Preparation uses sorted runs and per-run savepoints; successful locks survive
later row rollback. A busy run defers only its own rows with retained diagnostics,
while other runs and direct jobs can commit in the same batch. Run-row acquisition
uses `NOWAIT`; advisory and table-lock waits retain the five-second cap or a
stricter caller timeout. Direct-only reaping requires no new workflow-run grants.
Bulk claiming is outside this completion/reaper lock-order guarantee.

Regression tests observe identified PostgreSQL waiters instead of assuming
that a delay establishes an interleaving. A real scheduler-loop test moves a
future fire near due during a partial pass and verifies that its next wake
materializes it once, before the ordinary polling interval.

### Operator TUI status line

`runledger-tui` shows the current fetch error in its status line even after an
earlier notice. A notice is never cleared, so it previously hid every later
database failure while cached rows stayed on screen.

### Scheduling workspace hygiene

Remove two SQLx offline metadata files whose queries no longer exist, from all
three caches. Crate-level rustdoc links now point at this repository.

### Native PostgreSQL test dependencies

`runledger-test-support` now calls Bollard directly, removing Testcontainers and
its mandatory unmaintained `astral-tokio-tar` dependency (`batter-z6nw`, X286).
Public fixture signatures, PostgreSQL 18 provisioning, loopback port allocation,
failed-start cleanup, the optional process reaper and
`TESTCONTAINERS_COMMAND=keep` remain supported. Runtime-owned cleanup also
removes a successfully started container whose startup waiter was cancelled;
this requires the runtime to remain alive.

### Shared pool construction

**Breaking:** `RunledgerDatabase::connect` and `connect_lazy` moved to explicitly
caller-owned `low_level` functions. Protected consumers share an already registered
`PgProfiledPool` instead. No deprecated shim: it would retain the unregistered
canonical construction path. No persisted schema change or deployment ordering.

```rust,ignore
// Before:
let db = RunledgerDatabase::connect(options, profile, 4).await?;
let db = RunledgerDatabase::connect_lazy(options, profile, pool_options)?;
// After, protected startup:
let shared = batter_sqlx::pool_in(slot, pool_options, options, profile)?;
let db = RunledgerDatabase::from_profiled(shared.clone())?;
// After, standalone native owner retaining explicit cleanup obligations:
let db = runledger_postgres::low_level::connect_database(options, profile, 4).await?;
let db = runledger_postgres::low_level::connect_database_lazy(options, profile, pool_options)?;
```

### Scheduler and reaper backlog drain

The scheduler ran one `claim_batch_size` pass per `schedule_poll_interval`
(defaults 16 and 30 s), so more than 32 due schedules a minute per instance, or
any cron firing more often than the poll interval, lagged; catch-up coalescing
then silently dropped the intermediate occurrences (`batter-70qx.3`).

- A committed scheduler pass that claimed a whole batch, counting claimed rows
  whose failed materialization was deferred, is followed by another pass after
  a yield and a shutdown check. Every committed row then fires after the pass
  clock and failed rows are deferred 30 s, so the next pass claims other rows.
- After a smaller pass the scheduler waits until the earliest active fire, but
  at least 500 ms and at most `schedule_poll_interval`. A failed pass, or a
  failed read of the earliest fire, still waits the whole poll interval. The
  post-commit hint owns a read transaction with a one-second statement cap,
  preserving stricter caller settings and awaiting rollback before pool reuse.
  This bounds its table-lock wait without cancelling durable materialization;
  pool acquisition retains the pool's configured timeout (`batter-70qx.11`).
- The reaper sweeps again at once only when a batch filled its limit, reaped at
  least one lease, and the reaped-lease observer owner is below its cap. A batch
  of only deferred rows waits for `reaper_interval`, even with a 1 ms
  `reaper_retry_delay_ms`.
- Both loops check shutdown between passes and never cancel a pass in progress,
  so a committed reaper batch still reaches terminal-hook delivery with its
  existing bounded shutdown window.
- Coalescing semantics are unchanged but now documented as applying whenever
  the scheduler lags by at least one cron period, not only after downtime. Each
  coalesced commit logs a warning with the schedule id, name and dropped
  occurrence count, capped at 1000 (`dropped_occurrences_capped`). Not fixed:
  the next fire is computed from the jittered fire time, so a
  `max_jitter_seconds` window at least as large as the cron gap skips
  occurrences.
- Added `runledger_postgres::jobs::earliest_active_schedule_fire_at`, a read without row locks
  read of the earliest active `next_fire_at` through the existing partial index.
  It reads only columns the `ScheduledDispatch` grant group already covers.

No public signature, `JobsConfig` field, validation rule or persisted schema
changes. Each scheduler pass that does not fill its batch adds one indexed
earliest-fire read; otherwise passes become more frequent only while a backlog
exists or a fire is due sooner than the poll interval.

### Callback panic diagnostics

Runtime log events no longer print panic payloads. Dead-letter hook, lifecycle
observer, reaper terminal-hook and reaped-observer panic warnings drop their
`panic` field. Job-task, observer-task, terminal-hook and reaped-observer
join-failure events replace the formatted `error` field with `task_id`,
`is_panic` and `is_cancelled`, because a Tokio `JoinError`'s Display and Debug
include the payload. Event messages and the other fields are unchanged, so
alerts keyed on the message text still match; queries that read the removed
`panic` or `error` fields need updating.

Supervised runtime-loop join failures also include the Tokio `task_id` alongside
their existing loop name and panic/cancellation flags (`batter-70qx.12`).
Regression coverage exercises real panic and cancellation joins, gates scheduler
and reaper shutdown at an identified pass, checks the wait after a failed hint,
captures coalescing warnings across commit success/rejection, and retains both
hint-read and rollback errors after backend termination.

`RuntimeShutdownFailure::LoopJoin` and `DescendantJoin` now return `None` from
`Error::source()`, so chain-walking reporters such as `anyhow` and `eyre` no
longer print the payload. Read the join through the variant's `source` field
instead. `Signal` and `LoopInvalidConfig` keep their sources, and Display and
Debug output are unchanged. This is a behavior change, not a compile-breaking
cut: the variants, field names and types are the same.

Retained evidence keeps the payload: `RuntimeCallbackFailure::Panicked { message }`,
`report.signal_panic()`, `RuntimeTaskRecord::error` and `RuntimeLoopRecord::result`.
The process panic hook still prints payloads unless the application installs
a redacting hook such as Batter's `redacting_panic_hook`.

### Added

- **Breaking:** replace both single-intent pool readers with
  `PgIntentScope::reconcile_job_enqueue_intent` (also available in queue and
  policy scopes). The result is exhaustive `IntentReconciliation`, with opaque
  metadata and a required same-scope job for `Promoted`. Choose an exact
  `JobScope`; an absent result never proves rollback or permits replay.

  ```rust,ignore
  // Before: legacy optional organization, or explicit read scope.
  let row = get_job_enqueue_intent_by_id(pool, Some(org), id).await?;
  let row = get_job_enqueue_intent_by_id_with_scope(
      pool, JobReadScope::Organization(org), id).await?;
  // After: both call shapes use the transaction owner and exact scope.
  let evidence = run_atomic(database, async |mut tx| {
      tx.reconcile_job_enqueue_intent(JobScope::Organization(org), id).await
  }).await?;
  match evidence {
      IntentReconciliation::NotFound => { /* retain uncertainty */ }
      IntentReconciliation::Retained(intent) => match intent.state() {
          IntentCorrelationState::Pending => { /* await promotion */ }
          IntentCorrelationState::Conflicted => { /* resolve application conflict */ }
          IntentCorrelationState::Promoted(job) => { let _ = job.id(); }
      },
  }
  ```

  `None`/`Admin` no longer provides a wildcard single-intent lookup: authorize
  `JobScope::Global` or `JobScope::Organization(id)` explicitly. Administrative
  list APIs remain separate. No deprecated shim is supplied: the old pool/full-row
  form bypasses owned transaction continuity and the restricted metadata contract.
  Add `RunledgerOperation::IntentReconciliation` to the role's grant selection;
  it needs only selected metadata columns. No database migration, baseline deploy
  or staged persisted-data rollout is required (`batter-hw3k`).

- The protected migration runner builds the five bundled `job_queue` and
  `workflow_runs` indexes of `202605220001_enforce_enqueue_request_snapshots`,
  `202607280004_job_execution_resources` and
  `202609050001_job_summary_pagination` with `CREATE INDEX CONCURRENTLY`
  outside a transaction instead of blocking queue writes for the build. The
  canonical SQL and checksums are unchanged: `migrate_after_idempotency_cutover`
  records each such migration under its canonical checksum, commits the
  remaining statements first, then builds the declared indexes, and every later
  startup rebuilds one that is missing or `INVALID` after an interrupted build.
  Removing an `INVALID` one needs an immediately available exclusive table
  lock; refused attempts are retried for up to five seconds, after which a
  still-busy table fails startup with native `55P03`. Recover such a table by
  running `DROP INDEX CONCURRENTLY` on the `INVALID` index and restarting.
  A same-named relation that is not the declared index, whether a different
  definition (valid or `INVALID`), an index on another table or another kind
  of relation, is refused before the migration is recorded with the new
  `SchemaCompatibilityError::OnlineIndex` variant and `OnlineIndexProblem`, and
  `ensure_schema_compatible_after_idempotency_cutover` reports a missing,
  `INVALID` or differently defined declared index of an applied migration,
  or the transient `OnlineIndexProblem::BuildInProgress` while another session
  is still building one, including while that session holds the migration
  lock before the index exists. Each build runs with the pool profile's
  statement, lock and transaction timeouts lifted and restored afterwards, so
  a long in-flight transaction delays the build instead of cancelling it after
  the migration was recorded while the following cutover validation keeps the
  profile's bounds. A waiting build therefore has no library-owned time bound;
  the caller's deadline or cancellation is its only finite bound, as under
  Batter's protected startup allowance. The build session lifts
  `transaction_timeout` only where the server defines it; the executable suite
  runs only on PostgreSQL 18, so the branches taken on a server without that
  setting (PostgreSQL 16 and earlier) are unverified.
- `prepare_online_indexes_for_external_migrator` prebuilds, under the SQLx
  migration lock, the pending indexes whose canonical
  `CREATE INDEX IF NOT EXISTS` statement adopts them, so external tooling that
  applies the canonical SQL skips the blocking build. Its
  `OnlineIndexPreparation` report lists built, already valid and deferred
  indexes plus the pending ones that still block under external tooling. An
  adoptable index is deferred while an earlier bundled migration is unapplied,
  so the call succeeds on any supported upgrade path; apply through the
  preceding version and prepare again on a populated database.
  External tooling may run only after the call returned `Ok`; a leftover
  `INVALID` index is repaired by a rerun only while its migration is pending.
  A recorded migration whose checksum differs from the bundle or whose run
  failed is refused with `Incompatible(VersionMismatch)` or
  `Incompatible(Dirty)` before any build, as the protected runner refuses it.
  Validating `CHECK` constraints and same-transaction `VALIDATE CONSTRAINT`
  statements in bundled migrations keep their ordinary locks.
- INVALID removal locks and revalidates the actual object through
  transactional metadata removal, preserving foreign names swapped in after
  inspection. Each removal attempt requires an immediately available exclusive
  table lock and never queues for it; a refused attempt rolls back and the
  whole transaction, identity checks included, is retried with backoff for up
  to five seconds before native `55P03` is returned; no attempt starts once that
  budget has elapsed, even after a late backoff wake. Rollback failure, commit
  uncertainty and identity refusals are not retried. Per attempt, index lock
  waits are capped at 100 ms and metadata statement/transaction/idle timeouts
  at one second, sent in the same message as `BEGIN` so the server never holds
  the transaction idle without them. Exceeding the transaction or idle bound
  makes PostgreSQL end the session, which releases its table lock and the
  migration lock; startup
  returns that termination with its rollback, restoration and unlock failures
  as `MigrationCleanup`, and the next startup retries the repair. Long builds
  remain concurrent after commit. Lost removal commit acknowledgement is
  retained as `OnlineIndexRepairCommitUnconfirmed`, and rollback failure as
  `OnlineIndexRollback` with both causes. Cancellation does not prove remote
  termination. `ChangedDuringRepair` refuses a replaced INVALID identity, or
  one removed or renamed away after inspection; like the other repair
  failures it is never a top-level `OnlineIndex` error but the cause of
  `OnlineIndexExecution`, or that cause's `OnlineIndexRollback` operation error
  when rollback also fails, and a failed unlock wraps the execution in
  `MigrationCleanup`. The next startup builds a removed index.
- Verification, protected migration and pending-index preparation report
  `BuildInProgress` instead of repairing an active build. Visible
  `REINDEX INDEX CONCURRENTLY` progress counts when it names a replacement for
  the canonical INVALID index, correlated through the builder's granted lock on
  the original index; this preserves foreign-definition refusal and excludes
  other indexes on the same table. Hidden progress from a different-role
  manual builder is correlated through its visible PID/database and granted
  table lock (`ShareUpdateExclusiveLock` for a concurrent build, `ShareLock`
  for an ordinary one), which may defer another index on the same table; unrelated tables and
  databases remain independent. Progress lookup includes database identity, so
  an unrelated database's matching index OID cannot suppress local repair. No
  caller migration lock or new statistics privilege is required. When
  concurrent removal, a rename or the name swap of `REINDEX INDEX CONCURRENTLY`
  commits inside the verification snapshot, so the declared name no longer
  resolves to the snapshot's index in the current catalog, verification reports
  `BuildInProgress` while a builder or another session's migration lock is
  visible and `Missing` otherwise, never a foreign definition.
- Online index definition matching preserves predicate literals, accepts
  canonical fully quoted renderings under `quote_all_identifiers=on` without
  changing that setting, and accepts quoted schema names containing SQL
  delimiter text. Strict matching includes storage options, even an explicit
  default fillfactor; the migration guide documents resetting that extra option.
- External preparation refuses occupied non-adoptable names before building:
  matching valid/INVALID indexes return `ExternalCannotAdopt`, while foreign and
  active objects keep their distinct refusals. Only absent names are listed as
  external blocking builds, and empty preparation lists do not authorize
  non-index rollout steps. Preparation refuses newer incompatible Runledger
  history before any build, sharing the protected runner's history checks, and
  a cancelled preparation build's failure context retains no recorded migration
  version and leaves migration history unchanged. External-preparation examples
  stop for deferred indexes and blocking builds.
- Concurrent index builds enable `client_connection_check_interval` at one
  second or preserve a tighter positive setting, then restore the original
  value, so cancelling the runner can interrupt a disconnected build even while
  profile timeouts are lifted. This does not guarantee backend death across
  network failure or runtime death. `OnlineIndexExecution` errors retain the
  index, execution phase, acknowledged migration version and both build and
  restoration causes behind redacted formatting.
- These online-index APIs and diagnostics are additive: existing public paths
  and signatures are unchanged, new variants extend already non-exhaustive
  enums, and `OnlineIndexPreparation`, `OnlineIndexProblem` and the new error
  types are exported from the crate root. The new `OnlineIndexPhase` and
  `MigrationTimeoutSetting` enums are themselves non-exhaustive, so a later
  phase or bounding setting stays additive; match them with a wildcard arm.
  No public hard cut or deprecated shim is needed.
- `JobExecution::invocation()` returns an owned, cloneable `JobInvocation` that
  observes one handler invocation's exit. The worker ends it after the handler
  future is destroyed and before the outcome is persisted, whenever the
  invocation exits: success, continuation, returned failure, panic, deadline,
  lease loss found by progress or heartbeat, failed lease maintenance, or abort
  of the task that drives it. A graceful stop request alone does not end it.
  Observers use `ended()`, `has_ended()` or a synchronous `on_end` hook and
  cannot end the invocation. Each panicking waiter wake or hook is contained
  without skipping later notifications and retained as
  `RuntimeCallbackFailure::Panicked` evidence with callback
  `job_invocation_exit_hook`. The source-compatible `JobInvocationHookPanics`
  report includes waiter-wake panics before hook panics. Continuations and retries
  get fresh invocations. Waker cloning and destruction run outside the invocation
  mutex, including waiter replacement and removal, to permit reentrant state reads.
- `JobInvocationHookPanics::payloads()` provides borrowed diagnostics. Owner and
  report drop release string payloads but intentionally retain opaque panic
  allocations so their destructors cannot escape notification containment.
  The native worker borrows the report while recording every failure. Existing
  `into_payloads()` remains a low-level ownership transfer with caller-owned
  disposal.
- `JobExecutionServices` gains the provided method `invocation()`, which returns
  `None`. Existing custom services compile unchanged and make no exit claim, so
  consumers that need the signal reject them. To opt in, own one
  `JobInvocationOwner` per invocation and end or drop it when that invocation
  exits on every path, including task abort:

  Before:

  ```rust
  struct Services {
      deadline: Instant,
  }

  #[async_trait]
  impl JobExecutionServices for Services {
      fn deadline(&self) -> Instant { self.deadline }
      fn remaining_budget(&self) -> Duration {
          self.deadline.saturating_duration_since(Instant::now())
      }
      async fn persist_progress(&self, update: JobExecutionUpdate<'_>)
          -> Result<(), JobExecutionError> { /* lease-fenced commit */ }
  }
  ```

  After:

  ```rust
  struct Services {
      deadline: Instant,
      // One owner per invocation; dropping the services ends the invocation.
      invocation: JobInvocationOwner,
  }

  #[async_trait]
  impl JobExecutionServices for Services {
      // deadline, remaining_budget and persist_progress are unchanged.
      fn invocation(&self) -> Option<JobInvocation> {
          Some(self.invocation.invocation())
      }
  }
  ```

### Changed

- Caught main-handler panics now use the fixed message `Job handler panicked.`
  in durable failures and native settlement diagnostics. Panic payloads no
  longer reach queue, attempt, dead-letter or event records, dead-letter logs,
  or the TUI through this conversion. The `job.handler_panic` code, `PANICKED`
  classification and nonretryable behavior are unchanged. Application-created
  `JobFailure` messages remain verbatim and must not contain sensitive details.

- Raise the minimum supported Rust version from 1.94 to 1.98.1, the Batter
  workspace's pinned toolchain. No public item changes.
- When migration or preparation fails and advisory-lock release also fails,
  `SchemaCompatibilityError::MigrationCleanup(MigrationCleanupError)` retains
  both concrete errors through `operation_error()` and `unlock_error()`.
  Direct Debug/Display redact the causes; trusted accessors and error-source
  traversal can expose native details. Online execution/restoration context
  stays nested in the operation error. This is an additive outcome
  on the non-exhaustive error enum; existing public call shapes are unchanged.
- `migrate_after_idempotency_cutover` and
  `prepare_online_indexes_for_external_migrator` acquire the SQLx migration
  advisory lock by polling `pg_try_advisory_lock` on SQLx's own key instead of
  blocking in `pg_advisory_lock`. A waiting Runledger starter therefore holds
  no snapshot, so the lock holder's `CREATE INDEX CONCURRENTLY` cannot deadlock
  with it; a raw SQLx migrator or older binary blocked in `pg_advisory_lock`
  still can, so do not run one beside a starting Runledger process. The wait
  keeps the bound the blocking acquisition had: the smallest nonzero of the
  session's `statement_timeout`, `lock_timeout` and `transaction_timeout`
  fails it, and only when all of them are zero does it wait without bound. Lock
  acquisition and release-only failures keep surfacing as
  `SchemaCompatibilityError::Incompatible` and `MigrationUnlock`. A local wait
  expiry returns `MigrationLockTimeout` with a typed `MigrationTimeoutSetting`
  and duration, distinct from the server's database or connection failures.
  Each outstanding poll has an absolute local deadline. Checks before polling
  and before accepting its result also reject admission after scheduler delay
  or a late successful response; expiry does not prove remote termination.
- Failures while reading migration history in the protected runner now surface
  as `SchemaCompatibilityError::Query` rather than
  `Incompatible(MigrateError::Execute(..))`. Direct catalog reads use `Query`;
  online-index execution failures use `OnlineIndexExecution`, whose retained
  cause can be `Query` and whose phase/version preserve execution context.
- Job claims batch workflow updates, attempt inserts and lease-event inserts
  into three statements per nonempty batch, retaining individual audit rows,
  workflow status guards and the existing lease/resource transaction fences.

- Breaking: `JobDeadLetterInfo` carries a typed `origin`
  (`JobDeadLetterOrigin::Worker` or `JobDeadLetterOrigin::Reaper`) naming the
  runtime component that dead-lettered the job and invoked the hook, and
  `JobDeadLetterInfo::new` takes it as a fourth argument. Hooks distinguish
  reaper-originated dead letters by this field instead of inferring it from the
  dead-letter reason or the worker identity. Constructor calls must supply the
  fourth argument, and struct literals must include `origin`. Exhaustive struct
  patterns must bind `origin` or add `..`; ordinary access to existing fields
  remains compatible.

  Constructor calls (the example's caller is the reaper; a worker uses `Worker`):

  ```rust
  // Before
  let info = JobDeadLetterInfo::new(failure, reason, max_attempts);
  // After
  let info = JobDeadLetterInfo::new(
      failure, reason, max_attempts, JobDeadLetterOrigin::Reaper,
  );
  ```

  Struct literals:

  ```rust
  // Before
  let info = JobDeadLetterInfo { failure, reason, max_attempts };
  // After
  let info = JobDeadLetterInfo {
      failure, reason, max_attempts, origin: JobDeadLetterOrigin::Reaper,
  };
  ```

  Exhaustive patterns:

  ```rust
  // Before
  let JobDeadLetterInfo { failure, reason, max_attempts } = info;
  // After, when delivery origin affects policy
  let JobDeadLetterInfo { failure, reason, max_attempts, origin } = info;
  // Or, when the consumer deliberately ignores delivery origin
  let JobDeadLetterInfo { failure, reason, max_attempts, .. } = info;
  ```

  No one-release deprecated shim is kept. The former three arguments cannot
  determine the delivery component; defaulting to either origin would mislabel
  the other path. Rust cannot overload `new` by arity, and a function shim cannot
  preserve an old struct-literal or exhaustive-pattern shape. The explicit field
  and argument remain required; this migration note changes no runtime behavior.

- Reaper-originated dead-letter hooks receive the durable attempt's worker
  identity in `JobContext::worker_id`, the lease owner the claim recorded on
  both `job_queue` and `job_attempts`, instead of the fixed string `reaper`.
  Hooks that settle terminal callbacks by matching the context's worker
  identity against the persisted attempt now match reaped attempts too. A reaped
  terminal lease without a recorded owner, a state the claim path never
  produces, skips the hook with a warning rather than inventing an identity.

- A worker whose `max_global_concurrency` slots are all occupied now claims
  again as soon as one of its job tasks exits, instead of waiting out
  `poll_interval`. A pending stop request still takes precedence over a
  simultaneous exit, and the exit is observed and logged exactly as before; a
  crashed job task still requests supervised shutdown. Empty and partial claims
  still wait for `poll_interval`. Under a sustained backlog the worker issues
  more, smaller claim transactions: measured at 0.35 to 0.66 extra commits per
  job (about 2.2 rising to 2.5 to 2.9), with unchanged row writes per job.
- A worker whose stop request arrives while a claim is in flight no longer
  starts the jobs that claim returns. It releases each unstarted claim back to
  `PENDING` with requeue reason `WORKER_STOPPED_BEFORE_START`: the attempt is
  restored, the unstarted attempt row is deleted and any execution-resource
  claim is freed, so another worker can claim the job immediately. A failed
  release does not stop the releases after it. A release that no longer
  applies, because the attempt was already recovered, reassigned or settled,
  is logged as such; any other failure is logged and left to reaper recovery.
  Jobs spawned before the worker observed the stop still run to completion
  during drain.

### Upgrade notes

- `ensure_schema_compatible_after_idempotency_cutover` now refuses an applied
  database whose declared online index of `202605220001`, `202607280004` or
  `202609050001` is missing, `INVALID` or defined differently, including
  explicit storage options such as a default `fillfactor = 90`; earlier
  releases did not inspect these indexes. Run that read-only check against the
  database before deploying. Reset an extra option with
  `ALTER INDEX index_name RESET (fillfactor)`. Let
  `migrate_after_idempotency_cutover` rebuild a missing or `INVALID` index; on a
  table that never becomes idle, run `DROP INDEX CONCURRENTLY` on the `INVALID`
  index and restart. A foreign index under a declared name needs operator
  removal or renaming; Runledger never drops it.
- When a migration or preparation fails and releasing the advisory lock also
  fails, the error is now `SchemaCompatibilityError::MigrationCleanup` instead
  of `Incompatible`. Read the original through `operation_error()` and the
  unlock cause through `unlock_error()`. No public item was removed or renamed
  and `SchemaCompatibilityError` was already non-exhaustive, so no shim is
  needed.
- The protected runner records each declared migration before its concurrent
  build, so a build interrupted by a crash or cancellation leaves the migration
  recorded with its index missing or `INVALID`. This release repairs it on the
  next protected startup; earlier releases and a raw `MIGRATOR.run` neither
  repair nor report it. Before rolling back below this release, confirm that
  `ensure_schema_compatible_after_idempotency_cutover` passes. Otherwise let
  this release's protected startup repair the index first, or run
  `DROP INDEX CONCURRENTLY` on an `INVALID` leftover and rebuild the index with
  its migration's statement plus `CONCURRENTLY`.
- Bound a native call to `migrate_after_idempotency_cutover` or
  `prepare_online_indexes_for_external_migrator` with the caller's own deadline
  when a long writer could delay an online build; the library sets none.

## [0.13.0] - 2026-09-22

[Release source](https://github.com/bpcakes/batter/tree/runledger-v0.13.0/runledger)

- Breaking: replace borrowed transaction/session capabilities with `run_atomic`
  backed by Batter's SQLx foundation. Results leave the runner only after
  acknowledged disposition; uncertainty retains domain output/error. Consume
  `PgIntentScope` into `PgQueueScope` before enqueueing; intent recording after
  queue operations is unavailable. All atomic/snapshot sessions retire and
  acquisition resets inherited session state.
- Schema checks own one qualified REPEATABLE READ READ ONLY snapshot and return
  `SchemaCompatibilitySnapshot` using the existing migration-bundle identity.
  Remove caller-session verifier entry points; no view compatibility bridge remains.

### Added

- Breaking: consume `RuntimeShutdownReport::classify(self)` into
  `RuntimeSettlement::{Clean, StoppedWithFailures, Unsettled}` with distinct opaque
  payloads. Remove the public `is_success()`, `is_cooperatively_stopped()`, and
  repeatable `cleanup_decision()` APIs and `RuntimeShutdownCleanupDecision`.
  Only cleanup-safe payloads can yield one externally non-constructible
  `RuntimeShutdownCleanupPermit`; reports and payloads cannot be cloned or
  recovered for reclassification. Failed-but-stopped payloads return cleanup
  authority together with the process failure. Keep earlier callback interruption
  evidence sticky, explicitly classifying it as `Unsettled` even after later joins.
  The permit governs application adapters that require it; it does not identify
  an external pool or prevent callers from directly closing one.
- Add `RuntimeError::ShutdownBudgetOverflow` with both graceful and abort
  allowances when their sum cannot fit in a duration. Representable totals that
  cannot form a deadline still use `ShutdownTimeoutTooLarge` with the total.
- Separate handler execution evidence from durable outcome classification.
  A completed handler rejected by deadline or lease fencing no longer records
  a callback interruption or permanently disqualifies cooperative cleanup.
  Strict deadline precedence, lease fencing, pending-handler cancellation,
  and panic evidence remain enforced.
- Retain concrete SQLx begin/commit causes from scoped job cancellation and both
  operation and explicit rollback failures in `Error::RollbackFailure`. Its
  formatting is redacted; cancellation scope and durable event writes stay native.
- Keep descendant join notifications independent of the task registry's lifetime.
  Dropping the last runtime owner before an unjoined callback completes no longer
  drops the registry recursively under a shared-join notifier lock.
- Add owned `PreparedSupervisor` from `SupervisorBuilder::prepare` for lifecycle
  registration before native launch. Preparation validates the existing native
  configuration without starting loops; `build` retains its immediate-start
  behavior through the same preparation and launch implementation.
- Add `SupervisorShutdown::requested` for observing native stop independently of
  full settlement, and `request_shutdown_since` for propagating an enclosing
  owner's original stop clock without restarting native shutdown allowances.
- Add `Supervisor::shutdown_report` for callers that already know it is time to
  stop and have no external signal to wait on. It carries the identical report
  contract as `run_until_shutdown_report`.
- Add `RuntimeShutdownDriver` as the independently owned terminal waiter.
  Dropping either terminal waiter requests shutdown on the original stop clock
  while its independent owner continues settlement. Dropping a queued,
  unobserved report emits exactly one redacted diagnostic.
- Add `RuntimeShutdownSettlement::Interrupted` and
  `RuntimeShutdownFailure::SettlementInterrupted` for owner loss. Retained
  observations survive cancellation; incomplete evidence never permits cleanup,
  even with no known unjoined tasks. Update exhaustive matches for these states.
- Add `RuntimeShutdownReport::failure` returning a classified
  `RuntimeShutdownFailure` for logs, alerts and process exit codes. It is `None`
  exactly when classification would produce `Clean` and never authorizes
  dependency cleanup on its own; consuming `classify()` is the authority boundary. A
  triggering loop or descendant failure is reported ahead of anything observed
  while draining, and a cancellation caused by an abort the supervisor itself
  issued never outranks the failure that provoked it. `RuntimeLoopRecord` and
  `RuntimeTaskRecord` expose the same classification through `failure` and
  `cancelled_by_abort`, and `RuntimeCallbackFailure::callback` names the
  interrupted callback whatever its cause.
- Make `RuntimeShutdownReport` opaque and expose its retained evidence through
  read-only accessors. `RuntimeShutdownSettlement` represents settled,
  graceful-timeout, abort-timeout and interrupted outcomes as mutually exclusive states;
  abort-timeout structurally carries nonempty final unjoined evidence and its
  classification exposes a nonzero task count. A
  descendant-triggered cause retains the exact task identity used to select its
  primary failure.
- Add `Supervisor::run_until_shutdown_report` with a validated
  `RuntimeShutdownBudget`. The report retains all loop outcomes, descendant join
  failures, abort requests and unjoined tasks. Shared descendant joins survive
  worker/reaper destruction, including running/terminal observers and terminal
  hooks. Every stop path uses the original request time. Callback interruptions
  during shutdown retain their causes; earlier interruptions remain a bounded
  count and prevent claiming cooperative dependency cleanup.
- Add `Supervisor::startup_observer`, `RuntimeStartupObserver::wait_initialized`
  and typed startup snapshots. Every enabled runtime loop acknowledges after local
  initialization, independently of database success or queue activity. Shutdown
  and loop destruction prevent later acknowledgement from reviving startup;
  cancelled observer waiters do not change supervisor ownership.
- Add `ensure_schema_compatible_after_idempotency_cutover_with_connection` so
  applications with explicit cancellation-safe connection disposition can run
  the read-only schema verifier on a caller-owned SQLx PostgreSQL connection.
- Add explicit `JobReadScope` selection to job, event, log, and enqueue-intent
  reads through `get_job_by_id_with_scope`, `list_jobs_with_scope`,
  `list_job_events_with_scope`, `list_job_logs_with_scope`,
  `get_job_enqueue_intent_by_id_with_scope`, and
  `list_job_enqueue_intents_with_scope`, with `JobReadListFilter` and
  `JobEnqueueIntentReadListFilter` for scoped lists.
- Add `get_job_metrics_with_scope`, `get_job_continuation_metrics_with_scope`,
  and `get_job_enqueue_intent_metrics_with_scope` for exact global, exact tenant,
  or administrative visibility through `JobReadScope`. Intent metrics use
  `JobEnqueueIntentReadMetricsFilter`; job and continuation metrics preserve
  zero-count registered definitions.
- Add `get_job_payload_by_idempotency_key_with_scope` and
  `get_latest_job_payload_for_run_with_scope` using `JobScope::{Global,
  Organization}`. Payload lookups have no Admin wildcard because keys and JSON
  run IDs can repeat across scopes. These metric and payload APIs and the new
  intent metrics filter are available through `jobs` and `prelude`.
- Add shared `JobSpec`, `JobSpecs`, and `JobDefinitionSettings` for producers
  and workers, plus `JobCatalog::from_specs` and `try_handler_for_spec` to
  validate handler bindings against those definitions.
- Add `JobContract` and owned `JobSubmission` requests for typed producers,
  and opt-in `TypedJobHandler` adapters for decoding payloads at dispatch.
  Malformed payloads produce a terminal failure by default.
- Add `JobExecution` and `JobExecutionServices` for handler deadline and budget
  access, checkpoint reads, and lease-fenced progress and checkpoint writes.
  Handlers can opt in through `execute_with_services` or `JobExecutionHandler`.
- Add `enqueue_job_with_outcome` to manage its own transaction and return
  whether a job was inserted or an existing strict-idempotent request matched.
- Add `list_job_summaries` with `JobSummaryFilter`, `JobSummaryCursor`, and
  `JobSummary` for keyset pagination without JSON bodies, plus
  `get_job_statuses_with_scope` and `JobStatusRecord` for scoped bulk status reads.
- Add `migration_bundle`, `MigrationBundle`, and `RUNLEDGER_POSTGRES_VERSION`
  to inspect embedded migrations and compose application migration fingerprints.
  Live database compatibility still requires the existing startup checks.
- Add `WorkflowDagBuilder::step` and `external` for fluent step insertion, plus
  `active_key` and `clear_active_key` for workflow active-key configuration.

### Changed

- Breaking: remove the `Supervisor` terminal methods `join`, `shutdown`,
  `shutdown_with_timeout` and `run_until_shutdown`. Their `Ok(())` meant observed
  loop completion, not settlement of registry descendants still aborting after a
  loop's own drain timer, and nothing in the type stopped a caller from releasing
  dependencies on it. A supervisor now has exactly two terminal methods,
  `run_until_shutdown_report` and `shutdown_report`, and both return a
  `RuntimeShutdownDriver` synchronously. Awaiting the driver yields a
  `RuntimeShutdownReport`.
- Breaking: `run_until_shutdown_report` accepts an opaque
  `RuntimeShutdownSignal`, constructed with `ctrl_c()`, `fallible(future)`,
  `infallible(future)`, or `pending()`. Custom futures must be
  `Send + 'static` and cancellation-safe: dropping them must not leave detached
  application children. The tracked `shutdown_signal` descendant is polled and
  destroyed on the runtime captured during preparation, and its join is settled.
  On Unix, custom Tokio runtimes used with `ctrl_c()` must enable I/O or all
  drivers; otherwise the missing signal driver is retained as signal-panic and
  descendant-join evidence.
- Breaking: add `RuntimeShutdownCause::SignalFailed` and
  `RuntimeShutdownFailure::Signal { source }` for returned signal errors.
  `RuntimeShutdownReport::signal_error()` retains the typed
  `RuntimeShutdownSignalError`, whose `Error::source()` exposes the original
  error while Debug and Display redact it. Every observed returned error is
  retained and denies success while native settlement continues, but a normally
  destroyed and joined signal does not by itself deny cleanup. First-cause
  arbitration alone controls cause and failure priority. Signal-triggered
  stop is published when signal output or a polling panic is observed, before
  guarded destruction. Both use one arbitration transition so a blocking
  destructor cannot postpone the stop request or its budget clock. Destruction
  and join remain tracked; the registry structurally
  identifies the exact first-cause signal so it is not aborted by its own stop.
  When another cause starts shutdown, cancellation of a library-authored Ctrl-C
  or pending listener requested by its registry owner is accounted after its join
  proves guarded destruction. A force-aborted custom listener retains its
  cancellation failure; panic and unjoined signal work also deny cleanup. Public
  task records expose accounted built-in cancellation through
  `cancelled_by_owner()` without exposing a misleading join failure.
  `RuntimeTaskRecord` is now construction-closed:
  its private lifecycle disposition intentionally prevents downstream struct
  literals from inventing inconsistent cancellation evidence. Consume records
  from `RuntimeShutdownReport::descendants()` and inspect their public fields,
  `failure()`, `cancelled_by_abort()`, and `cancelled_by_owner()` instead.
  Signal-failure Debug output preserves the redacted
  `RuntimeShutdownSignalError` type marker.
  Signal polling and destruction panics remain `DescendantJoin` failures,
  deny cleanup, and no longer interrupt the settlement owner.
- Breaking: add `RuntimeShutdownFailure::SignalPanicked` as the defensive
  classification when a report retains signal-panic evidence without its
  correlated descendant join failure. Normal supervised signal panics remain
  `DescendantJoin` failures. If the polling panic won first cause but its join
  is still unavailable, `SignalPanicked` takes precedence over later native
  failures or owner-issued cancellations. The retained panic directly denies
  cleanup and
  success regardless of Tokio join classification; add the new arm to exhaustive
  matches and use `RuntimeShutdownReport::signal_panic()` for phase evidence.
- Guard shutdown signals from construction through destruction. Catch polling
  before separately destroying the future so combined poll/Drop panics cannot
  abort the process at that boundary. Unsubmitted destruction panics are
  contained with redacted diagnostics. Add `RuntimeShutdownSignalPanic` and
  `RuntimeShutdownReport::signal_panic()` to retain polling, destruction, or both
  observations with redacted Debug output. The primary normalized panic remains
  fatal through the tracked signal join; non-string payload allocations are
  retained rather than invoking unknown destructors.
- Breaking: `RuntimeShutdownCause::DescendantFailure` is now a struct variant
  carrying `{ task, id }`, and `RuntimeShutdownCause` no longer has
  `#[non_exhaustive]`. Exhaustive matching is intentionally supported for
  `RuntimeShutdownCause`, `RuntimeShutdownSettlement`,
  `RuntimeShutdownFailure`, `RuntimeShutdownSignalPanic`, and
  `RuntimeCallbackFailure`; adding variants requires a breaking release.
- Breaking: remove the `RuntimeError` variants `TaskExitedUnexpectedly`,
  `TaskJoin`, `DescendantJoin`, `ShutdownTimeout` and
  `ShutdownTimeoutAfterTaskError`, which existed only to carry the removed
  methods' first error. `RuntimeShutdownFailure` classifies the same outcomes
  from a report without discarding the rest of the evidence. `RuntimeError`
  retains configuration, registry, runtime-context and budget-representability
  errors.
- Keep abort-request evidence without rejecting cooperative cleanup when the
  task's observed join succeeds. Abort requests that lose to normal completion
  no longer count as historical callback interruptions.

- Breaking: an owned transaction whose `COMMIT` does not confirm success returns
  the top-level `Error::CommitUnconfirmed`, never a `QueryError` kind or
  `ConnectionError(String)`. The outcome is unknown rather than failed, so an
  exhaustive `Error` match must decide what to do and SQLSTATE classification
  cannot turn a deferred COMMIT failure into a business-rule rejection. This
  applies to every Runledger function that commits its own transaction (enqueue,
  claim, lifecycle completion, schedules, workflows, reaper, admin mutations,
  cancellation) and to the sources retained by `SchedulerError::CommitTransaction`
  and the catalog commit failures. `CommitUnconfirmed` retains the SQLx source,
  SQLSTATE and fixed operation text, exposes `CODE`
  (`db.transaction_commit_unconfirmed`) and `CLIENT_MESSAGE`, and redacts the
  source when formatted. It does not authorize replay.
- Breaking: an owned cancellation begin failure has the fixed internal query code
  `db.transaction_begin_failed`. The added `QueryErrorKind::TransactionBeginFailed`
  variant requires exhaustive-match updates.
- Clarify that enclosing stop-clock propagation and dependency settlement use
  the same first-request clock and complete report contract through both terminal
  methods.

- Best-effort observers and dead-letter hooks share a callback owner that catches
  future-destruction panics as well as polling panics. Timeout or intentional
  abortion no longer turns an observer's destruction failure into a fatal native
  descendant exit. Interruption evidence remains retained and forbids cooperative
  cleanup; unexpected main job-task failures remain fatal.

- Supervision actively observes descendant joins while native loops are blocked.
  Caught reaped-observer destructor panics remain settlement failures. Registry
  notifications poll only the affected joins; nonblocking harvests observe ready
  tasks even after Tokio's cooperative poll budget is exhausted.
- Shutdown-boundary harvests also inspect finished descendant handles once, so
  delayed notifications or concurrent collection cannot hide completed joins in
  the final report. Normal task observation remains notification-driven.

- Breaking: cancellation begin errors now use `Error::QueryError` with a
  concrete SQLx source instead of `ConnectionError(String)`. The added public
  `Error::RollbackFailure` variant requires downstream exhaustive matches to add
  an arm. Failed rollback wraps the original operation, including not-found or
  invalid-state classification, without replacing it.
- Owned cancellation explicitly uses READ COMMITTED, independently of session
  defaults, for mutation and missing-job classification in the same transaction.
- Uncaught native descendant panics and unexpected cancellations stop the
  supervisor and remain the report's primary failure. Intentional best-effort
  observer cancellation does not stop processing.

- Upgrade SQLx from 0.8.6 to 0.9.0 and raise the minimum Rust version to 1.94.
  Update dynamic SQL and migration APIs while retaining bound request values
  and the existing `_sqlx_migrations` history table.
- Keep exact-scope payload lookups indexable under generic prepared plans.
- Remove redundant timeout-policy statements and duplicate locking from progress
  writes while preserving locked-state validation, lease fencing, and audit
  atomicity. Document and test strict handler deadline precedence.
- Breaking: `JobCompletion` now keeps progress and checkpoint state private.
  `.progress(done, total)` validates non-negative values and `done <= total`,
  returning `Result`; use the new accessors when inspecting a completion.
- Breaking: `runledger_test_support::ScopedEnv::set` is now `unsafe` because a
  crate-local mutex cannot guarantee exclusive access to the process-wide
  environment. Prefer injected configuration or child-process environments.
- Keep `CatalogError::CommitFailure` behind the `runledger-postgres` error
  boundary instead of exposing `sqlx::Error` directly.
- Document the signed 64-bit microsecond and timestamp representability limits
  for handler continuation delays.

### Upgrade notes

- Update exhaustive `runledger_postgres::Error` matches for `RollbackFailure`.
  Inspect `pair.operation` for the original query classification and retain
  `pair.rollback` separately. A wrapped not-found result is not a clean rollback.
  Cancellation begin failures no longer match `ConnectionError`; inspect the
  retained SQLx source for outage diagnostics. Query classification alone does
  not authorize retry.
- Add an `Error::CommitUnconfirmed` arm to exhaustive `runledger_postgres::Error`
  matches, and stop treating commit failures as `ConnectionError`. Do not route
  this arm into a generic retry: the transaction may have committed. Read the
  durable state back, or repeat only operations that are idempotent by key.
  Report `CommitUnconfirmed::CODE`/`CLIENT_MESSAGE` to clients instead of a
  failure that claims nothing happened.
- Migrate off the removed `Supervisor` terminal methods. `shutdown()` and
  `shutdown_with_timeout(timeout)` become `shutdown_report(budget)`;
  `run_until_shutdown(signal, timeout)` becomes
  `run_until_shutdown_report(signal, budget)`; `join()` becomes
  `run_until_shutdown_report(RuntimeShutdownSignal::pending(), budget)`. Build the budget
  with `RuntimeShutdownBudget::new(graceful, abort)`, splitting the old single
  timeout into cooperative drain time and abort/join time. The unbounded waits of
  `join` and `shutdown` have no replacement on purpose: every stop now states a
  budget. Await the returned `RuntimeShutdownDriver` to obtain the report.
- Replace Ctrl-C wrappers with `RuntimeShutdownSignal::ctrl_c()`. Wrap custom
  signals with `fallible(future)` for `Result<(), E>` or `infallible(future)`
  for `()`; fallible errors require `Error + Send + Sync + 'static`.
  Migrate borrowed shutdown signals to owned `async move` captures that satisfy
  `Send + 'static`, ensure cancellation safety, and keep the captured runtime
  alive and driven until settlement finishes. On Unix, enable I/O or all drivers
  on a custom captured Tokio runtime before using `ctrl_c()`.
- Replace unit patterns for `RuntimeShutdownCause::DescendantFailure` with
  `RuntimeShutdownCause::DescendantFailure { task, id }`, or
  `RuntimeShutdownCause::DescendantFailure { .. }` when identity is not needed.
  Add arms for `RuntimeShutdownSettlement::Interrupted { .. }`,
  `RuntimeShutdownFailure::SettlementInterrupted`,
  `RuntimeShutdownCause::SignalFailed`, and
  `RuntimeShutdownFailure::Signal { .. }` and `SignalPanicked` in exhaustive
  matches. Exhaustive matches must also cover
  `RuntimeShutdownSignalPanic::{Poll, Destruction, PollAndDestruction}` and
  `RuntimeCallbackFailure::{TimedOut, Panicked, LeaseMaintenance}`.
- Replace `result?` or boolean checks after a terminal method with
  `match report.classify()`. `Clean(clean)` supplies `clean.into_cleanup_permit()`;
  `StoppedWithFailures(stopped)` supplies `(permit, failure)` through
  `stopped.into_parts()`; `Unsettled(unsettled)` supplies only a process failure
  through `unsettled.into_failure()`. Require and consume the permit in the
  dependency cleanup adapter and propagate failures after any permitted cleanup.
  Inspect a payload's borrowed `report()` before consuming it for full diagnostics.
  A historical observer timeout remains `Unsettled`; remove unconditional shutdown
  success assertions from production integrations. Update downstream callers in
  the same upgrade; no database or persisted-job migration is required.

- Use Rust 1.94 or later and SQLx 0.9 in applications that share pools,
  transactions, or SQLx types with Runledger. SQLx 0.8 types are incompatible.
  Install `sqlx-cli` 0.9.0 before refreshing offline query metadata. This
  dependency upgrade does not add or alter database migrations.
  Pool shutdown waits for checked-out connections; drop idle listeners before
  awaiting `PgPool::close`.
- Apply `202609050001_job_summary_pagination` before starting the new runtime.
  Its two ordinary index builds block queue writes until the SQLx migration
  commits; schedule an appropriate deployment window. The migration is recorded
  in `_sqlx_migrations`, but is deliberately outside the custom
  `runledger_migration_history` compatibility fence. The current startup guard
  still requires it. See the README migration guide for rollout details.

- Scope APIs are additive and require no new database migration. Legacy metric
  calls still aggregate all scopes when the organization filter is absent;
  legacy payload lookups remain tenant-only. Use the `_with_scope` variants for
  exact-global reads and authorize the chosen scope in application code.

- Update completion builders to handle the `Result` returned by `.progress`
  and replace direct `progress_done`, `progress_total`, or `checkpoint` field
  access with `progress_done()`, `progress_total()`, and `checkpoint_value()`.
- Serialized `JobCompletion` values with partial or invalid progress are now
  rejected during deserialization; valid existing representations are
  unchanged. Before deploying strict readers, update or stop legacy writers,
  back up application-stored completions, and read them into `serde_json::Value`
  or an application-owned legacy DTO for repair. Restore both counts from
  authoritative application state so `0 <= progress_done <= progress_total`;
  if they cannot be recovered, retain the record for manual repair or explicitly
  discard its progress update by setting both fields to null. Preserve all other
  fields, validate with `serde_json::from_value::<JobCompletion>`, and persist
  repaired JSON before enabling strict readers. The
  [`JobCompletion` rustdoc](runledger-core/src/jobs/runtime_types.rs) includes a
  runnable migration example. This concerns application-serialized completions;
  no Runledger database migration is required for this change.

## [0.12.0] - 2026-08-26
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.11.0...v0.12.0)

### Fixed

- Keep polling a job handler and its timeout while a lease heartbeat waits on
  the same `job_queue` row as an in-flight progress transaction, preventing the
  worker from self-deadlocking and exhausting its database pool. The runtime
  schedules and bounds each complete heartbeat attempt at one third of the
  configured lease TTL, including for directly configured one- and two-second
  leases. Heartbeat and progress transactions preserve stricter database
  settings while applying a five-second row-lock cap and thirty-second
  transaction cap. Handler completion scopes the five-second cap to initial
  `job_queue` row acquisition, then restores the caller's lock policy before
  workflow propagation. A heartbeat that exhausts its lease-maintenance budget
  stops the handler and leaves its consumed attempt for ordinary reaper retry
  or dead-letter recovery on the PostgreSQL 18 baseline.

### Changed

- Breaking: add `PostgresLockNotAvailable` to the public, exhaustive
  `QueryErrorKind` enum so runtimes can distinguish retryable PostgreSQL
  `55P03` lock contention from unrelated persistence failures. Downstream
  exhaustive matches must handle the new variant before compiling against
  0.12.

### Upgrade notes

- No new database migration is required after 0.11.0. Complete the 0.11
  workflow-step/job-link expand/drain/contract rollout before deploying 0.12.
- Update exhaustive `QueryErrorKind` matches for `PostgresLockNotAvailable`.
  Application-facing error handling should continue to prefer stable
  `QueryError::code()` values.

## [0.11.0] - 2026-08-24
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.10.1...v0.11.0)

### Added

- Add typed `JobRunningUpdate` / `mark_job_running{,_for_lease}` transitions
  and stage-free `JobOrdinaryProgressUpdate` /
  `update_job_ordinary_progress{,_for_lease}` APIs. A running transition
  commits its checkpoint and progress in the same durable transaction.
- Add handler-derived `JobCatalog::{handler, try_handler}` registration and
  matching `handler_with_definition_overrides` variants.
- Add explicit `JobCancellationScope` and `WorkflowRunReadScope` APIs, including
  `cancel_job_with_scope` and the workflow read helpers suffixed with
  `_with_scope`, so callers cannot confuse global, organization, and admin
  visibility.
- Add `JobFailureKind::is_retryable` as the authoritative retryability query.

### Deprecated

- Deprecate stage-bearing `JobProgressUpdate` and
  `update_job_progress{,_for_lease}`. They remain source-compatible migration
  paths until downstream callers adopt the typed lifecycle APIs.
- Deprecate `JobCatalog::{job, try_job}` and their
  `job_with_definition_overrides` variants. Use the corresponding `handler*`
  APIs so the handler supplies the catalog identity once.

### Changed

- Make `workflow_steps.job_id` the sole stored workflow-step/job relationship.
  The paired `202608240001_expand_workflow_step_job_link` and
  `202608240002_contract_workflow_step_job_link` migrations support an
  expand/drain/contract rollout while old 0.10 writers are retired.
- Diagnose expand-window trigger drift per expected trigger through
  `WorkflowJobLinkTriggerDiagnostic` and typed
  `WorkflowJobLinkTriggerProblem` values. The compatibility guard validates
  rollout safety while accepting triggers that fire on a safe superset of
  update columns.
- Use one authoritative filtered/unfiltered claim statement after PostgreSQL 18
  custom-plan, generic-plan, cardinality, skew, and contention benchmarks
  demonstrated plan and throughput parity.
- Breaking: replace `CompleteExternalWorkflowStepInput.terminal_status` and
  `.output` with `outcome: ExternalWorkflowStepTerminalOutcome`, which encodes
  output only for successful completion.
- Breaking: replace `JobEnqueueIntentOutcome.status` and `.promoted_job_id`
  fields with a typed `state`; use `status()` and `promoted_job_id()` for the
  previous flattened views.
- Breaking: consolidate `JobEnqueueIntentRecord` lifecycle fields into a typed
  `state`. Existing flattened field reads must use the lifecycle accessors,
  including `promotion_error()` for structured error details.
- Breaking: make `EphemeralDatabase` identity fields private; use `name()` and
  `url()` when inspecting a test database.

### Removed

- Breaking: remove the deprecated in-place `requeue_job` API and its wildcard
  nullable scope. Recover canceled or dead-lettered direct jobs through
  `compare_and_requeue_job` or `compare_and_requeue_job_tx`; replay successful
  direct jobs into a new lineage-linked job through
  `compare_and_replay_succeeded_job` or its transaction form.

### Upgrade notes

- Before upgrading source to 0.11, migrate every `requeue_job` caller. Observe
  and authorize the exact job scope; `organization_id: None` was an admin
  wildcard and must not become `JobScope::Global`. For canceled or
  dead-lettered jobs, derive `CompareAndRequeueJob` from the observed row,
  choose an explicit progress/checkpoint policy, and handle every typed
  no-mutation outcome. For `SUCCEEDED`, provide a stable replay request key and
  use successful replay so the source row and output remain immutable.
- Construct `CompleteExternalWorkflowStepInput` with
  `ExternalWorkflowStepTerminalOutcome::Succeeded { output }`, `Failed`, or
  `Canceled` instead of setting terminal status and output independently.
- For `JobEnqueueIntentOutcome`, replace `.status` and `.promoted_job_id` field
  reads with `status()` and `promoted_job_id()`.
- For `JobEnqueueIntentRecord`, replace removed lifecycle field reads with
  `status()`, `promoted_job_id()`, `promotion_attempts()`,
  `last_attempted_at()`, `promoted_at()`, and `conflicted_at()`. Replace
  `last_error_code` / `last_error_message` with `promotion_error()` and its
  `code()` / `message()` methods.
- Replace direct `EphemeralDatabase.name` and `.url` field access with
  `name()` and `url()`.
- Apply `202608240001_expand_workflow_step_job_link` first, deploy 0.11, and
  drain all 0.10 writers and leases before applying
  `202608240002_contract_workflow_step_job_link`. See the staged migration
  procedure in the README; applying the contract migration is the rollback
  boundary for 0.10 binaries.

## [0.10.1] - 2026-08-20
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.10.0...v0.10.1)

### Changed

- Refresh supported Rust dependencies while retaining SQLx 0.8.6. Test
  infrastructure now uses Testcontainers 0.28, and the TUI uses Ratatui 0.30.2
  with Crossterm 0.29, removing the duplicate Crossterm 0.28 dependency branch.

## [0.10.0] - 2026-08-19
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.9.1...v0.10.0)

### Added

- Add durable job enqueue intents for atomically recording application state
  and future background work before a job definition exists. Standard workers
  promote registered types through ordinary enqueue semantics; public APIs
  expose strict idempotency, status lookup, backlog metrics, and bounded cleanup
  of old promoted intents. Per-intent savepoints and bounded exponential retry
  metadata isolate persistent database failures without starving later work.

### Changed

- Declare Unix-like operating systems as the only supported platform and remove
  the unused Windows container-reaper implementation.
- Drain full enqueue-intent promotion batches without an idle poll delay, and
  add independent promoter configuration plus a supervisor opt-out for worker
  processes that do not use enqueue intents.
- Promoted enqueue intents now retain linked `job_queue` rows with
  `ON DELETE RESTRICT`. Applications can remove links for exact retained job
  IDs inside the same caller-owned transaction before deleting queue rows.
  Promotion and exact-ID retention use a transaction-scoped shared/exclusive
  fence so their queue-row lock orders cannot deadlock; cutoff-based intent
  cleanup remains available for independent retention.
- Keep the shared PostgreSQL 18 test container process-scoped and add optional
  process-liveness cleanup for normal exit, aborts, and forced termination.
  Reaper startup is bounded and degrades without blocking database-backed tests
  when the Docker CLI is unavailable or unresponsive.
- Sanitize deferred reaper query-error logs. The structured fields
  `error_internal_message`, `error_source`, and `error_has_source` are replaced
  by `error_constraint`; update log-based alerts and dashboards when upgrading.

### Upgrade notes

- Apply migration `202608180001_job_enqueue_intents` before deploying workers
  with intent promotion. Once an application adopts enqueue intents, promoted
  rows intentionally fence deletion of their linked `job_queue` rows. Queue
  retention must delete exact promoted-intent links with
  `delete_promoted_job_enqueue_intents_for_jobs_tx` in the same transaction
  before deleting those jobs. Select candidate IDs without row locks and call
  the helper as the transaction's first lock-taking operation. That transaction
  must use `READ COMMITTED`; stronger isolation returns
  `job.intent_retention_unsupported_isolation`. The helper deletes
  promoted-intent links before locking the selected jobs, preserving the
  canonical intent-before-job order. Intent writers must likewise record before
  any same-transaction operation that can lock a queue row. Deploy that
  retention path to every retention caller before enabling intent writers.
  Deployments that do not record intents have no linked rows and their existing
  retention behavior is unchanged.
- Intent promotion is enabled by default for every worker-enabled supervisor so
  durable requests self-drain. Each supervisor independently polls even when no
  intents are pending. Idle passes use one non-locking eligibility query and do
  not open a transaction or acquire the retention fence. Capacity plans should
  include that query rate; use the intent-specific polling configuration or
  disable redundant promoters, while retaining promoter coverage for every type
  that can receive intents.

## [0.9.1] - 2026-08-12
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.9.0...v0.9.1)

### Added

- Add the validated `WorkflowStepExecution` and `WorkflowJobStepExecution`
  views, exposed through `WorkflowStepEnqueue::execution()`. Existing workflow
  builders, getters, persistence shapes, and execution behavior remain
  unchanged.

### Changed

- Split schedule persistence, job-definition storage, workflow enqueue and
  recovery, failure transitions, claimed-job execution, worker tests, TUI input
  state, and test support into focused internal modules without changing their
  public behavior.
- Include the repository's MIT license text in every published crate archive.
- Harden release verification with packaged-license and semantic-versioning
  checks, current GitHub Actions dependencies, and a publication preflight that
  requires the exact remote commit's CI run to be successful.

### Testing

- Stabilize the packaged retry smoke test and expand regression coverage for
  workflow-step validation, cancellation lock ordering, worker execution,
  search state, and module-boundary refactors.

No schema migrations have been added since 0.8.0.

## [0.9.0] - 2026-08-09
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.8.0...v0.9.0)

### Added

- Add `JobLeaseIdentity` and typed `_for_lease` variants for heartbeat,
  progress, success, failure, and continuation lifecycle writes. The value
  keeps the job ID, run number, attempt, and worker ID together as one exact
  lease fence; the runtime now uses that identity throughout heartbeat and
  completion persistence. Existing positional lifecycle functions remain
  source-compatible wrappers.

### Changed

- Consolidate workflow step validation and persisted workflow snapshot codecs
  so DAG building, append validation, append idempotency, and strict recovery
  decoding share their structural rules without changing their public error
  contracts.
- Split queue claim/enqueue, job admin, workflow runtime/release/recovery,
  worker completion, reaper terminal-hook, and workflow-result waiting logic
  into focused internal phases. Checked `READ COMMITTED` capabilities and
  explicit workflow lock/release phase types now encode transaction and lock
  invariants while preserving external behavior.
- Replace remaining nested `mod.rs` roots with named module files and isolate
  lock-wait timing observations in the runtime cancellation regression tests.

### Documentation

- Refresh the README, downstream integration guide, LLM summary, public API
  documentation, and maintainer routing guides for the 0.8 contracts and the
  0.9 lease-identity API.

No schema migrations have been added since 0.8.0.

## [0.8.0] - 2026-07-28
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.7.0...v0.8.0)

### Added

- Add explicit, persisted workflow-step handler continuation through
  `WorkflowStepEnqueueBuilder::allow_handler_continuation()`. The default
  remains disabled, external steps cannot opt in, and a committed continuation
  atomically advances the same job to a fresh run while returning its workflow
  step from `RUNNING` to `ENQUEUED` without releasing dependencies or
  recomputing terminal workflow state.
- Add handler-selected retry timing with `JobRetryTiming`,
  `JobFailure::retry_not_before_delay`, and
  `JobFailure::retry_not_before`. Handler timing is a lower bound: PostgreSQL
  schedules the later of ordinary policy backoff and the handler hint, using the
  database clock. Attempts and events persist the requested not-before time,
  effective time, policy delay, and winning source.
- Add reusable workflow active keys with explicit `Inserted`,
  `ExistingActive`, and `ExistingIdempotent` enqueue outcomes. Claims are
  scoped globally or by organization (not by workflow type) and release only
  after terminal work is quiescent; collision classification remains atomic
  across terminal handoff, and keys are limited to 512 bytes.
- Add durable single-permit execution resources. A job acquires its optional
  resource atomically before leasing; blocked jobs consume neither an attempt
  nor a worker claim slot, and exact run/attempt/worker ownership is released
  across every lease-ending lifecycle path. Keys coordinate globally across
  organizations, claim batches deduplicate queued heads per key before applying
  their limit, and successful direct-job replay preserves the source resource
  constraint. Resource-head discovery uses a bounded window rather than an
  unbounded backlog scan; concurrent claimers or a dense same-key window may
  therefore return a short batch. PostgreSQL rejects a constrained lease that
  lacks its exact durable claim, so an older worker fails loudly rather than
  silently bypassing mutual exclusion.
- Add immutable workflow recovery through `recover_workflow_run`. Recovery
  creates a new run, records durable source lineage, replays the canonical
  enqueue snapshot plus append history, preserves active/resource constraints,
  retains resolved per-step queue settings when job-definition defaults change,
  uses each source step's latest persisted payload, rejects legacy runs that
  cannot be reconstructed safely, bounds request keys, and prevents
  recovery-only retention from erasing request idempotency.
- Add a forward continuation-metrics view migration that rejects malformed
  continuation event payloads while preserving both kindless 0.6 and
  discriminated 0.7 event compatibility.
- Add regression coverage for SQLx's raw-migrator advisory-lock failure mode
  and document `MIGRATOR` as an inspection surface rather than the supported
  startup migration path.

### Changed

- Breaking for direct struct-literal consumers: `JobFailure` now carries private
  optional retry timing and must be built with its constructors, while
  non-exhaustive `JobFailureUpdate` carries both `policy_retry_delay_ms` and the
  optional handler `retry_timing`; construct it with `JobFailureUpdate::new`
  and `with_retry_timing`. Exhausted, terminal, and panicked failures ignore
  timing.
- Breaking for direct struct-literal consumers:
  `WorkflowDagStepValidationInput` adds handler-continuation and execution-
  resource fields, while `WorkflowStepDbRecord` adds the corresponding
  persisted fields. `WorkflowDagStepValidationInput` is now non-exhaustive and
  constructed with `WorkflowDagStepValidationInput::new`.
- `WorkflowRecoveryRequest` and `WorkflowRecoveryOutcome` are non-exhaustive;
  construct requests with `WorkflowRecoveryRequest::new` and its scope/source
  step setters.
- Deprecate `JobFailure::retry_after` and `JobFailure::retry_at` in favor of
  `JobFailure::retry_not_before_delay` and `JobFailure::retry_not_before`,
  making the lower-bound scheduling semantics a compile-time migration signal.
- `RetryScheduledAt` now represents any handler-selected not-before lower
  bound, including a relative delay converted to its database-clock timestamp;
  `requested_retry_at` carries that resolved absolute boundary.
- `job_attempts.retry_delay_ms` and the matching retry-event field now retain
  ordinary policy delay even when a handler not-before bound wins. Existing
  dashboards must use `effective_next_run_at` and `retry_timing_source` instead
  of deriving the committed schedule from `retry_delay_ms`. Retry events retain
  `requested_retry_at` and `next_run_at` as legacy aliases alongside the
  clarified `requested_retry_not_before` and `effective_next_run_at` fields.
- Harmless zero or pre-PostgreSQL-range handler lower bounds now fall back to
  ordinary retry policy instead of turning an otherwise retryable failure into
  a terminal invalid-timing failure.
- Every new workflow now persists a canonical enqueue snapshot for safe
  recovery, duplicating step payload JSON in `workflow_runs.enqueue_request`;
  high-volume operators should account for the additional retained storage.
- Workflow recovery now rejects unknown canonical snapshot fields, and
  `workflow_run_mutations.mutation_kind` enforces the currently supported
  `APPEND_STEPS` history shape.
- Harden release preparation and publication with resumable version
  preparation, locked external-consumer resolution, packaged TUI verification,
  remote branch/tag preflights, and a dry-run push before crate publication.
- Point crate metadata, generated changelog links, and source documentation at
  the current `bpcakes/runledger` repository.

### Fixed

- Require caller-owned workflow recovery transactions to use `READ COMMITTED`
  so a retry that waits behind an equal request reloads the committed lineage
  instead of reaching the recovery uniqueness constraint with a stale snapshot.
  The pool-owning recovery API now establishes that isolation explicitly.
- Preserve workflow dependency blocking, attempt history, checkpoint/progress,
  lease fencing, and job-row-before-step-row lock order across handler
  continuation, including continuation/cancellation races in both lock orders.
- Keep reusable workflow active keys reserved when a single leased workflow job
  is canceled, deferring release until the canceled handler's lease quiesces.
- Reconcile terminal workflow active claims during bounded reaper sweeps even
  when a custom writer does not call the Rust release hook. A database trigger
  marks terminal claims release-pending so idle sweeps use the partial cleanup
  index instead of scanning every live active claim.
- Fill execution-resource claim batches after per-key deduplication and reclaim
  stale resource ownership when its fenced lease has expired. Resource-claim
  inserts use consistent resource-key order to reduce cross-filter deadlock
  risk, resource-head windows use queue-order index scans rather than sorting
  the complete keyed backlog, already-owned dense keys do not starve unrelated
  resources, and cleanup does not get ahead of an owning job row awaiting its
  reaper turn. Reaped lease transitions now commit before bounded
  coordination-claim cleanup; detailed results report released-claim counts and
  cleanup errors, while the runtime logs failures and batch saturation.
- Reject Unicode-whitespace-only active, execution-resource, and recovery keys
  in database constraints as well as Rust validation.
- Mirror handler-continuation restrictions in both workflow-step and lightweight
  DAG validation.
- Exclude null, wrong-typed, and otherwise malformed handler-continuation event
  payloads from 24-hour and active-continuation metrics.
- Show compact-table and workflow-detail keyboard hints only when the selected
  row actually opens a detail view.

Release 0.8.0 requires
`202607250001_harden_continuation_metrics_payload_validation` and migrations
`202607280001_workflow_step_handler_continuation` through
`202607280005_workflow_recoveries` before any 0.8 runtime loop or persistence
API runs. Keep the new write paths unused until the documented 0.7-to-0.8
writer and lease quiescence fence has completed.

## [0.7.0] - 2026-07-25
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.6.0...v0.7.0)

### Added

- Add pool-owning `compare_and_requeue_job` for standalone typed recovery; it
  owns a `READ COMMITTED` transaction and commits every normal typed outcome.
  Add `CompareAndRequeueJob::from_observed_job`,
  `NonRequeueableJobStatusError`, and `TryFrom<JobStatus>` for
  `RequeueableJobStatus` so callers can derive exact scope, terminal status, and
  run expectations from an observed job without hand-copying them.
- Add first-class, idempotent successful-job replay through
  `CompareAndReplaySucceededJob`, `CompareAndReplaySucceededJobOutcome`,
  `compare_and_replay_succeeded_job`, and
  `compare_and_replay_succeeded_job_tx`. Replay preserves the successful source
  and output, creates a fresh run-1 direct job, requires a stable replay request
  key and reason, and persists source/replay lineage.
- Add `get_job_continuation_metrics` and `JobContinuationMetricsRecord` with
  per-job-type 24-hour continuation volume, current continuation-created-run
  count, and maximum active run-depth signals. Current-run correlation lets the
  active lookup use the existing job/run event index.
- Add migration `202607190001_job_replays_and_continuation_metrics`, which
  creates `job_replays` and the dedicated `job_continuation_metrics_rollup`
  view. It remains compatible with Runledger's filtered released 0.6.0 startup
  and schema guards during expand-first rollout by relying on SQLx history
  without advancing the custom compatibility-fence history.
- Add a PostgreSQL 18 activation and rollback runbook for the 0.6 continuation
  and recovery fence, including copyable lease, cancellation-quiescence,
  current-run continuation-drain, continuation-rate, and run-depth queries.
- Add a production continuation adoption guide covering versioned checkpoints,
  idempotent slices, application-owned deadlines, canary rollout, and alerts,
  backed by a compile-checked external-consumer smoke test that also exercises
  typed recovery, successful replay, and continuation metrics.
- Show each `REQUEUED` event's reason in the TUI and show the selected
  continuation's next run number, timestamp, and microsecond delay; event search
  now includes payload fields. Add searchable dashboard continuation volume,
  current continuation-created-run count, and maximum active run depth, with
  filtering and Enter navigation sharing the same fields.
- Show successful-replay `ENQUEUED` provenance in the TUI, and add a stable
  `requeue_kind` discriminator to new `REQUEUED` payloads while retaining the
  kindless 0.6.0 continuation fallback during mixed-version rollout.
- Add `JobEventRecord::decoded_payload()` with typed, non-exhaustive views of
  Runledger-authored requeue and successful-replay payloads. Raw JSON remains
  available, while malformed and future payloads degrade to compatibility
  fallbacks instead of failing event reads.

### Changed

- Clarify that the 0.6 rollout fence applies to every pre-0.6 job-state writer,
  that continuation has no global feature switch and remains optional, and that
  applications using deprecated `requeue_job` must still complete a typed
  recovery migration after quiescence.
- Document the exact legacy recovery migration: an omitted organization was a
  wildcard rather than global scope, reset state is the compatibility policy,
  and legacy error cases become typed no-mutation outcomes.
- Document successful replay as a compare-and-create operation with exact source
  expectations, required idempotency metadata, source-preserving semantics, a
  fresh replay job, and Runledger-managed lineage.
- Document the two additive-migration code-rollback choices: preferably leave it
  applied and use Runledger's filtered startup or schema guard; an exact older
  raw `MIGRATOR.run(...)` rejects the newer SQLx history row and therefore needs
  patched startup or the destructive newer down migration with explicit
  acceptance of replay-lineage and replay-idempotency loss.
- Standardize the pool-owned compare/requeue and successful-replay transaction
  lifecycle so begin/isolation/commit failures use contextual query errors and
  rejected operations are explicitly rolled back.

### Fixed

- Preserve replay idempotency during queue retention by blocking deletion of a
  replay job while its successful source remains; source deletion and one-shot
  retention of both endpoints still remove lineage safely.
- Avoid global continuation-event aggregation for exact-scope metrics queries by
  using a predicate-pushable rollup on PostgreSQL 18.
- Keep TUI event filtering, selection, and rendering on one search predicate,
  and avoid constructing searchable fields or serializing payloads while search
  is inactive. Keep dashboard rendering, search, and Enter navigation on one
  exact formatted row, and admit whole optional column tiers only when their
  widths, spacing, borders, and selection marker fit the terminal.
- Reduce dashboard-refresh latency by running its independent reads concurrently
  with fail-fast sibling cancellation, and avoid rechecking transaction
  isolation after pool-owned recovery wrappers have already established
  `READ COMMITTED`.
- Validate pool-owned successful-replay request identity before acquiring a
  connection, while retaining the same independent validation for caller-owned
  transactions.

Release 0.7.0 requires migration
`202607190001_job_replays_and_continuation_metrics` before successful-replay or
continuation-metrics APIs are used.

## [0.6.0] - 2026-07-18
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.5.0...v0.6.0)

### Added

- Add successful bounded job continuation through
  `JobCompletion::continue_now()` and `JobCompletion::continue_after(...)`.
  Direct-job continuation closes the current attempt successfully, retains
  optional progress/checkpoint state, advances the same job to a fresh pending
  run, and records a `REQUEUED` handler-continuation event only for the exact
  live lease.
- Add caller-transaction compare-and-requeue through
  `compare_and_requeue_job_tx`, `CompareAndRequeueJob`,
  `CompareAndRequeueJobOutcome`, exact `JobScope`, and
  `RequeueableJobStatus`. Missing jobs and stale expectations are explicit
  no-mutation outcomes, and successful jobs are not representable as a recovery
  expectation.
- Add explicit `JobRequeueStatePolicy` selection so compare-and-requeue callers
  can preserve committed progress/checkpoints or deliberately reset them. The
  selected policy is included in the recovery event.
- Add `enqueue_job_with_outcome_tx`, `JobEnqueueOutcome`, and
  `JobEnqueueDisposition` so transactional callers receive the job ID, locked
  status/run snapshot, and inserted-versus-existing result without querying
  Runledger tables directly.
- Add `QueryErrorKind` for the small set of PostgreSQL errors that drive
  compile-checked worker policy; stable string codes remain available for
  external diagnostics.

### Changed

- Breaking: `JobCompletion` now has a continuation disposition and keeps its
  disposition/final output private so `ContinueAfter + output` is
  unrepresentable. Use the supplied constructors plus `disposition()` and
  `output()` instead of struct literals or direct field access.
- Breaking: `JobContext` now exposes the committed `checkpoint` for the claimed
  run so continuation handlers can resume from state persisted by the previous
  run. Older serialized contexts still deserialize with `checkpoint: None`.
- `JobCompletionPersistenceOperation` adds `Continuation` for failed
  continuation persistence observer events. The enum remains non-exhaustive.
- Add `JobContinuedEvent` and `JobLifecycleObserver::on_job_continued` so every
  successful continuation has a typed, post-commit observer outcome ordered
  after that run's running callback.
- Preserve deserialization of pre-0.6 `JobCompletion` values by treating a
  missing disposition as terminal success.
- Deprecate the pool-owning `requeue_job` compatibility API, whose optional
  organization argument can mean an unconstrained lookup and whose accepted
  terminal states include `SUCCEEDED`. New recovery code should use the exact,
  typed transactional API.
- The deprecated `requeue_job` compatibility API now reports an active canceled
  lease as the retryable conflict `job.cancellation_not_quiesced` instead of the
  permanent-looking `job.invalid_state_transition`; callers may retry after the
  retained lease expiry.
- Keep `enqueue_job_tx` as the UUID-only compatibility API with key-share
  concurrency for existing keyed rows; it now composes safely with
  compare-and-requeue. The enriched outcome API deliberately takes a
  mutation-ready lock for same-transaction recovery.
- Require `READ COMMITTED` for compare-and-requeue, return live mismatches
  without retaining a row lock, and return `CancellationNotQuiesced` while a
  canceled handler's original lease window is still active.
- Establish PostgreSQL 18 as the minimum supported and authoritative baseline
  for production use, diagnostics, DB-backed tests, and SQLx metadata; an
  equivalent function supplied by an extension on an older server is not a
  supported substitute.
- Document the required two-phase pre-0.6 to 0.6 rollout: deploy 0.6 to workers,
  reapers, and admin/API/repair writers with continuation and new recovery
  disabled; wait for all pre-0.6 processes and old leases to quiesce; then
  enable. After activation, rollback must disable those features, drain
  pending/leased jobs whose current run was created by a handler continuation to
  terminal, quiesce canceled live lease markers, and stop every 0.6 writer
  before any pre-0.6 process starts.

### Fixed

- Treat continuation delays outside the persisted timestamp range as terminal
  handler errors instead of persistence failures that replay the same
  deterministic invalid completion. Continuation timestamps are calculated
  exactly at PostgreSQL's microsecond precision without floating-point interval
  conversion.
- Reject workflow-managed continuation as a terminal handler error, and make
  continuation output unrepresentable through `JobCompletion` constructors or
  deserialization instead of silently discarding it.
- Preserve operation-specific, source-neutral wording when completion progress
  is invalid, with PostgreSQL as the single authoritative validator after
  durable fields are coalesced.
- Restore organization-specific idempotency lookup predicates so PostgreSQL can
  use the matching partial unique index instead of scanning a job type.
- Report success, failure, and continuation completion lease mismatches through
  `on_job_lease_lost` instead of generic persistence-failure events.
- Prevent compare-and-requeue from returning an expectation mismatch whose
  reported status and run exactly equal the caller's expectation when the job
  becomes terminal between `READ COMMITTED` statements.
- Deliver the last committed checkpoint to both worker- and reaper-originated
  dead-letter hooks.
- Consolidate the shared advance-to-next-pending-run reset into one internal
  transition while retaining the continuation path's mutation-time lease-expiry
  recheck.
- Centralize `REQUEUED` event payload construction, rejection rollback policy,
  and completion-persistence-failure observer delivery so all lifecycle paths
  retain the same field names and error semantics.
- Prevent keyed enqueue followed by compare-and-requeue in one transaction from
  deadlocking with another recovery transaction: the enriched enqueue path
  takes `FOR NO KEY UPDATE` from the outset, while the legacy UUID path uses
  `FOR KEY SHARE`, which is compatible with recovery's `FOR NO KEY UPDATE`.
- Avoid retaining a row lock after compare-and-requeue reports an active
  cancellation fence or rejects a workflow-managed job.
- Omit a null `lease_quiesces_at` field from pending-job `CANCELED` events while
  preserving the timestamp for cancellation of a live lease.

Release 0.6.0 requires no database migration.

## [0.5.0] - 2026-07-09
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.4.0...v0.5.0)

### Added

- Add job lifecycle observers for worker and reaper transitions through
  `JobLifecycleObserver`, `JobLifecycleObservers`,
  `SupervisorBuilder::with_job_lifecycle_observer`,
  `run_worker_loop_with_observer`, and `run_reaper_loop_with_observer`.
- Add typed observer events for running, success, failure, completion
  persistence failure, lease loss, and lease reaping.
- Add outcome-returning persistence APIs with
  `complete_job_success_with_outcome`, `complete_job_failure_with_outcome`,
  `JobSuccessCompletionOutcome`, and `JobFailureCompletionOutcome`.
- Add per-lease reaper diagnostics through `ReapedLeaseRecord`,
  `ReapedLeaseDisposition`, and
  `ReapExpiredLeasesDetailedResult::reaped_leases`.

### Changed

- Deliver terminal observer events only after the corresponding database
  transaction commits, preserve per-job running-before-terminal ordering, and
  bound observer concurrency and shutdown draining.
- Isolate dead-letter and reaper terminal hooks from panics, timeouts, and
  shutdown races while preserving committed terminal deliveries.
- Serialize successful completion with concurrent progress writes and validate
  the coalesced persisted progress before committing.
- Persist execution-start markers for direct claims and use historical running
  events as a rolling-deploy fallback when diagnosing expired leases without a
  renewal heartbeat.
- Move shared PostgreSQL row decoders and runtime shutdown/task-group logic into
  dedicated internal modules.

### Fixed

- Avoid treating progress written after a renewal heartbeat as evidence that a
  running lease never renewed.
- Prevent observer callbacks and terminal hooks from starving later worker or
  reaper batches or causing unbounded shutdown.
- Stabilize database-backed worker and reaper timing regressions under loaded
  CI hosts.

## [0.4.0] - 2026-06-15
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.3.0...v0.4.0)

### Added

- Add durable workflow result handles:
  `WorkflowDagBuilder::result_step`,
  `WorkflowRunEnqueueBuilder::try_result_step_key`,
  `enqueue_workflow_run_handle`, `retrieve_workflow_run_handle`,
  `workflow_run_handle`, `WorkflowRunHandle::get_status`,
  `WorkflowRunHandle::get_run`, `WorkflowRunHandle::get_result`, and
  `WorkflowRunWaitOptions`.
- Expose successful job completion output on `JobQueueRecord`.
- Add `count_workflow_runs` and `WorkflowRunCountFilter` for dashboard/admin
  workflow counters.
- Add classified job-payload UUID array mutation outcomes with
  `JobPayloadUuidArrayFieldUpdate` and
  `JobPayloadUuidArrayFieldUpdateRejection`.
- Add catalog job definition overrides with
  `JobCatalogDefinitionOverrides`, `job_with_definition_overrides`, and
  `definition_overrides`.
- Add catalog-owned schedule registration and sync APIs:
  `CatalogJobScheduleSpec`, `JobCatalog::schedule`,
  `sync_schedules`, `sync_schedules_with`, `sync_schedules_exact`,
  `sync_schedules_exact_with`, and `JobCatalogScheduleSyncScope`.
- Expand `runledger-tui` keyboard handling with search, type filters,
  command palette, paging, payload view toggles, ID copy, and refresh pause.

### Changed

- Breaking: `JobHandler::execute` now returns `JobCompletion`, allowing handlers
  to persist compact workflow result output with `JobCompletion::with_output(...)`.
- Breaking: the stage-bearing `JobProgress` completion type was removed; use
  `JobCompletion::success()` or `JobCompletion::with_output(...)`. In-flight
  progress updates still use `JobProgressUpdate`.
- Breaking: low-level completion inputs gained output fields:
  `JobCompletionUpdate::output` and `CompleteExternalWorkflowStepInput::output`;
  set them to `None` when no workflow result output is returned.
- Breaking: public read DTOs now expose result metadata through
  `JobQueueRecord::output`, `WorkflowStepDbRecord::output`, and
  `WorkflowRunDbRecord::result_step_key`; manual construction and exhaustive
  struct patterns must account for the new fields.
- Breaking: `cancel_workflow_run_tx` is now a no-op for any already-terminal workflow run
  (`SUCCEEDED`, `COMPLETED_WITH_ERRORS`, or `CANCELED`) and returns the existing
  run unchanged; previously only already-canceled runs were skipped, so
  canceling a succeeded run would flip it to `CANCELED`.
- `WorkflowRunWaitOptions::default()` now waits up to five minutes by default;
  set `timeout: None` to opt into waiting indefinitely.
- Direct `requeue_job` calls now reject workflow-managed jobs with
  `job.workflow_requeue_not_supported`; use workflow APIs for workflow step
  recovery or append/cancel flows instead.
- Breaking: `update_job_payload_uuid_array_field` now returns
  `JobPayloadUuidArrayFieldUpdate` instead of `bool`, so callers can distinguish
  `Updated`, `NotFound`, and rejected mutations for workflow-managed jobs,
  idempotent request snapshots, and jobs that are no longer pending or claimed.
- `JobsConfig::validate` rejects directly constructed invalid runtime configs;
  supervisor construction returns `RuntimeError::InvalidJobsConfig`, and
  low-level loops can exit with `RuntimeLoopExit::InvalidConfig`.
- Catalog schedule sync applies each spec's `is_active` value on every sync,
  while lower-level `upsert_job_schedule` preserves existing active state on
  conflict.
- Active schedules require enabled job definitions. Schedule writes/activation
  can return `job_schedule.definition_not_found_or_disabled`, and disabling a
  definition referenced by an active schedule returns
  `job_definition.active_schedule_exists`.
- The scheduler materializes at most one stale fire after downtime, then
  coalesces `next_fire_at` to the first future fire instead of replaying every
  missed cron tick.

## [0.3.0] - 2026-05-27
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.2.1...v0.3.0)

### Added

- Expose schedule active state
- Add workflow DAG builder
- Add job catalog sync API

### Documentation

- Add task-oriented copy-paste examples
- Fix review findings for agent docs and CI
- Improve schedule API docs and missing-row handling

### CI

- Add GitHub CI with pinned toolchain and security checks.

  Introduce a consolidated PR workflow for linting, testing, and cargo-deny, plus Dependabot and MSRV pinning so CI matches local development.
- Fix cargo deny CI runner

## [0.2.1] - 2026-05-25
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.1.2...v0.2.1)

### Added

- Address review findings for idempotency cutover
- Publish test support crate

### Fixed

- Fix workflow transaction consistency
- Bound workflow release lock waits
- Fix external consumer smoke version pinning

### Changed

- Refactor workflow transaction consistency
- Enforce enqueue request snapshot cutover

### Documentation

- Improve runtime supervisor and agent-facing docs

## [0.1.2] - 2026-05-19
[Compare changes](https://github.com/bpcakes/runledger/compare/v0.1.1...v0.1.2)

### Added

- Add retry delay overrides

### Fixed

- Restore scheduled fire time metadata

## [0.1.1] - 2026-05-17

### Added

- Add crate metadata and explicit workspace dependency versions
- Add MIT license metadata to all crate Cargo.toml files
- Add migration history tracking and external consumer smoke testing

  - Create runledger_migration_history table to track applied migrations
  - Vendor migrations into runledger-postgres/migrations/ for packaged crate consumption
  - Add build.rs to enforce sync between workspace-root and vendored migrations
  - Implement runledger_postgres::migrate() and ensure_schema_compatible() APIs
  - Add external consumer smoke test to validate packaged crate functionality
  - Exclude smoke test crate from workspace default members
  - Update documentation with consumer setup modes and testing guidance
  - Exclude smoke test lockfile from version control
- Add automated release workflow scripts
- Add validation for max_attempts, timeout_seconds, and idempotency key

### Changed

- Initialize SQLx query cache and Rust project configuration
- Refresh SQLx offline cache
- Implement workflow cancellation locking and refresh SQLx cache

  - Add locking module for workflow state management with advisory locks
  - Update runtime to coordinate cancellations with proper lock ordering
  - Add test for workflow cancel lock order validation
  - Refresh SQLx offline mode cache for new query signatures

### Documentation

- Add SQLx cache and update publishing documentation

  - Document SQLx cache strategy with per-crate directories
  - Add refresh-sqlx-cache.sh script guidance
  - Include publishing workflow and dependency order
  - Add runledger-postgres SQLx query cache
