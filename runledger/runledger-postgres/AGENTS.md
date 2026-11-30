# runledger-postgres agent guide

## Purpose
PostgreSQL persistence for durable execution: queue lifecycle, workflow DAG state machine, schedules, runtime configs, and logs.

## Key entrypoints
- `src/lib.rs`: crate API and shared DB error/result types.
- `src/jobs.rs`: public jobs/workflow DB API exports.
- `src/jobs/types/claimed.rs`: `ClaimedJob` and the identity of its claim.
- `src/jobs/queue/{enqueue,claim,lifecycle,reaper}.rs` and
  `src/jobs/queue/lifecycle/*`: queue persistence paths.
- `src/jobs/workflows/*`: workflow run/step persistence and dependency resolution.
- `src/jobs/admin/*`: admin reads, payload mutation, metrics, and direct-job recovery.
- `src/jobs/runtime_configs.rs`: per-job runtime config persistence.
- `src/jobs/logs.rs`: job log persistence.

## Edit here for X
- Job enqueue/claim behavior: `src/jobs/queue/{enqueue,claim}.rs`.
- Heartbeat/progress/completion behavior: `src/jobs/queue/lifecycle/*`.
- Retry/dead-letter and lease cleanup behavior: `src/jobs/queue/lifecycle/failure.rs`,
  `src/jobs/queue/reaper.rs`.
- Workflow runtime/dependency transitions: `src/jobs/workflows/runtime/*`.
- Workflow snapshot encoding/decoding: `src/jobs/workflows/snapshot.rs`.
- Workflow run creation/read APIs: `src/jobs/workflows/enqueue.rs`, `src/jobs/workflows/read.rs`.
- DB error categorization: `src/error.rs`, `src/error/classify/*`.

## Invariants
- `atomic/reconciliation.rs` owns single-intent metadata correlation in one SQL
  snapshot. Require an exact scope and a same-type, same-scope job for promoted
  evidence; never add payload or diagnostic columns to this reader or its grants.
  Missing retained evidence cannot prove rollback or authorize resubmission.
- Prefer direct cutovers only for internal persistence-layer refactors within one coordinated deploy. Changes to persisted queue, workflow, runtime-config, or log/event contracts require backward compatibility or an explicit staged rollout; update dependents in the same change.
- Preserve audit/event writes when altering queue lifecycle.
- The earliest schedule-fire hint owns a read transaction with a one-second
  statement cap, preserving stricter caller settings. Await rollback on success
  and error so pool reuse restores settings; retain both causes if rollback also
  fails. It takes no row locks, but table-lock waits still need that bound.
- Completion, append, step-key listing for update and cancellation take the
  `workflow_runs` row `FOR UPDATE` before step rows (`WorkflowRunRowLock` in
  `jobs/workflows/locking.rs`); their step-row lockers, dependency release and
  status recompute require that proof. The reaper prepares all associated runs
  in sorted order before any row mutation, outside row savepoints. Failed run
  preparation defers only its rows; never retry preparation after processing
  begins. Job rows precede run rows; blocking release advisory locks precede
  run rows, while external completion and append retain nonblocking try-locks.
  Bulk claiming still updates steps without taking run locks; this is not a
  universal deadlock-freedom guarantee. Step ids follow insertion order, not dependency order, so
  never rely on step-id order alone to prevent cycles, and never take the run
  row `FOR SHARE` first and upgrade it later in the same transaction.
- Keep app/domain logic out of this crate.
- Every `job_queue` lease read (`JobQueueRow`, reaper batch lookup, pre-update
  `PENDING` claim candidate check, cancellation pre-update lock, direct payload
  UUID-array mutation, and pre-update unstarted-claim release classification)
  must decode range-checked `jobs/rows/timestamp.rs::RawPgTimestamp` columns
  through `jobs/rows/lease.rs::JobLeaseStateRow` into exhaustive `JobLeaseState`
  (using validated `JobLeaseOwner` and `JobAttemptNumber`) or `LeasedJobState`,
  rejecting contradictory persisted rows and out-of-range PostgreSQL timestamps
  with typed redacted `JobLeaseDecodeError` (`QueryError::lease_decode_error`,
  code `"job.invalid_persisted_lease_state"`). Never reintroduce independent
  nullable lease columns on `JobQueueRecord` or downgrade
  `ReapedLeaseRecord::worker_id` from `JobLeaseOwner`. Validate blank
  `worker_id` upfront at every `claim_*` entrypoint
  (`QueryErrorCategory::Validation`, `"job.invalid_worker_id"`), and exclude
  malformed `PENDING` candidates from claim slots and resource claims while
  logging bounded sanitized warnings before mutation.
- Each claim has its own identity. `trg_job_queue_status_transition` advances
  `job_queue.claim_generation` whenever a row enters `LEASED`, for old binaries
  too, and nothing resets it. Every lifecycle write that takes a
  `JobLeaseIdentity` compares the generation with the job, run, attempt and
  worker. The reaper passes the value from the row it locked. Keep the column on
  `job_queue`: after a lock wait, READ COMMITTED rechecks only the locked row, so
  an identity stored in another table can be stale. Only
  `ClaimedJob::from_claim` (and `jobs::test_support`) may build an identity. No
  read API, `JobQueueRecord` or `JobLeaseState` may expose the generation, or a
  stale task could adopt the current claim. Never add a lifecycle function that
  takes the fields separately. Do not grant `UPDATE` on the column.
  `migrations/status_trigger.rs` checks the trigger's wiring on both startup
  paths, but not its function body: a later additive migration may extend the
  body, and this binary must still start.
- Before and after changing claim, worker lease writes, unstarted-claim release,
  the reaper or lease decoding, follow the project skill
  `.claude/skills/verify-runledger-lease-handoff/SKILL.md`. It holds a TLA+ model
  and a live row-shape harness, and records the known findings and covered code.
- Reaper and unstarted-claim release started/unstarted classification share one
  exhaustive `AttemptExecution::decode` in `jobs/queue/attempts.rs`, rejecting
  missing `job_attempts` rows (`JobLeaseDecodeError::MissingAttemptRow`) and
  `WORKER_PRESTART` attempts with legacy `STAGE_CHANGED(running)` events
  (`PrestartAttemptHasLegacyStartEvent`), while keeping the legacy running-event
  fallback for existing `DIRECT` attempts only. Per-row decode and processing
  failures in the reaper are isolated and deferred via `job_queue.next_run_at`
  (never extending `lease_expires_at`, so expired worker identities remain
  fenced) onto `ReapExpiredLeaseDeferredError::lease_decode_error` without
  aborting healthy leases in the same batch or post-commit coordination cleanup.
- Compare-and-requeue (`jobs/admin/requeue_candidate.rs`, `recovery.rs`) and
  compare-and-replay (`jobs/replay/candidate.rs`, `replay.rs`) evaluate one
  shared SQL `CASE` classification per operation inside their candidate module;
  unlocked reads return payload-free `UnlockedRequeueClassification` /
  `UnlockedReplayClassification` (`BecameEligible`), while lock-only witnesses
  (`LockedEligibleRequeueCandidate` / `LockedEligibleReplaySource`) have no
  constructor outside their locking query. Lock/classification retries are
  bounded to a fixed limit returning `QueryErrorCategory::Conflict`, replay
  inserts use keyless `ReplayedJobEnqueue` + `InsertedJob`, and candidate
  invariants never rely on `debug_assert!`.
- Scoped cancellation preserves original SQLx begin/commit errors. Explicit
  rollback failure retains the operation error and rollback error together;
  neither default formatting nor automatic logging prints their contents. A
  failed commit does not establish whether cancellation happened or permit replay.
- Map every owned `tx.commit()` error with `Error::commit_unconfirmed(operation, error)`.
  Never use `ConnectionError` or `from_query_sqlx*` there: an unconfirmed commit is
  an unknown outcome, and SQLSTATE classification must not absorb it. `operation`
  is fixed text with no request data.

- The canonical transaction API is `run_atomic`, backed by Batter's SQLx
  foundation (which does not depend on Runledger). Outputs are released only after
  acknowledged disposition. PgIntentScope consumes into PgQueueScope: never expose
  intent recording after queue operations. Scopes own savepoint cleanup,
  transaction identity, cancellation disposition and exhaustive uncertainty.
  Never recreate public executor capabilities or borrowed resource views.
- Canonical startup/atomic work takes `RunledgerDatabase`, whose mandatory hooks
  are shared through the SQLx foundation's `PgProfiledPool`. Do not duplicate
  acquisition/release normalization in native adapters. Those hooks
  establish its immutable role/schema/timeout/tenant profile. Workers and ordinary
  APIs use that database's pool. After DISCARD, establish policy before BEGIN;
  never recover policy from arbitrary native hooks. Runledger allows one ordinary
  schema (no fallback); migrations, qualified verification and runtime agree.
- Required intent recording returns only accepted observations; known durable
  conflicts are typed rejections. Low-level observation is explicitly separate.
- Domain operations share internal SQL implementations with native persistence
  paths. PgQueryExecutor is only dispatch; mutation helpers also require the
  private PgTransactionalExecutor marker (DbTx/PgScopedSql only).
- Schema verification acquires its own REPEATABLE READ READ ONLY transaction,
  pins authoritative objects before the snapshot, qualifies names, and returns
  `SchemaCompatibilitySnapshot` after rollback acknowledgement. Caller session
  state cannot influence compatibility. The witness says nothing about later DDL.


Protected hosts construct one `batter_sqlx::PgProfiledPool` through `pool_in` and
share it with `RunledgerDatabase::from_profiled`, which validates one schema and
adds neither capacity nor a finalizer. Standalone native constructors are in
`low_level`; their callers own awaited closure and failure cleanup.

## Common commands
- `cargo check -p runledger-postgres`
- `cargo test -p runledger-postgres`
- `cargo clippy -p runledger-postgres --all-targets -- -D warnings`
