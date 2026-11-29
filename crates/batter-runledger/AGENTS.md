# Native runtime adapter guide

## Purpose

Translate Runledger initialization and complete native settlement into Batter
managed registration, reexport Runledger's phase-scoped atomic runner, and make
the native Runledger packages reachable through one facade dependency. Follow the
root Unix-only policy. Native task
ownership, durable job outcomes, registry/catalog policy and database provisioning stay native.

## Key entrypoints

- `src/lib.rs`: inert conservative registration (`register_in`), startup observation, stop propagation and native report.
- `src/low_level.rs`: explicit root callback-ownership escape hatch (`register_in_assuming_owned_callbacks`, `register_assuming_owned_callbacks`) with no crate-root alias.
- `src/lib.rs`: opaque `run_atomic` composition without native connection exposure.
- `src/lib.rs`: the `native` module reexporting `runledger-core`, `runledger-postgres`,
  `runledger-runtime` and, behind `test-support`, `runledger-test-support`.
- `src/phased_handler.rs`: protected `PhasedJob` registration, phase-scoped
  borrowed native services and complete failure classification.
- `src/phases.rs`: private `job_phases`, the one bridge from a native `JobExecution` to
  Batter `OperationPhases`, and its typed `JobPhasesRejection`.
- `src/test_support.rs` (feature `test-support`): `HandlerInvocation`, the
  worker-free drive of one handler to an exhaustive `HandlerExit`, with its
  in-memory `PersistedProgress`, for a fresh job (`new`) or a claimed job's
  context (`for_context`).
- `tests/lifecycle.rs`: actual native-supervisor contracts without PostgreSQL.
- `tests/earlier_interruptions_live.rs`: external-PostgreSQL pool-cleanup contracts
  for historical vs stop-time callback interruptions, selected by `scripts/sqlx_live.py`
  so `cargo test -p batter-runledger --features test-support --locked` stays database-free.
- `src/phases/tests.rs`: paused-time bridge arithmetic, rejection, phase,
  observer and isolation contracts through the native invocation owner.
- `src/test_support/invocation_tests.rs` and `tests/handler_progress.rs`: the drive's
  deadline, acceptance rule, destruction order and dispatch contracts, and its
  progress merge, declared retained progress, deadline refusal and budget
  acceptance, under paused time.
- Reference service: application schema, handler selection and dependency health.

## Edit here for X

Keep lifecycle translation here. Change native descendant accounting in Runledger,
process cleanup eligibility in Batter, and application policy in the consumer.

## Invariants

Accept only owned native preparation. Start it inside the managed factory after
validation, without awaiting before managed transfer. Never use a durable startup
witness. Native stop must drain peers before full settlement, and use the parent's
original timestamp. Preserve the original native report and conservative dependency
cleanup classification. Do not install tracing subscribers or print error contents.
NativeReport owns RuntimeSettlement and derives `ManagedDisposition` from its
unforgeable variants; never restore caller-writable report fields or reclassify
borrowed evidence. Keep `register_in` conservative after earlier callback
interruptions, and keep `low_level::register_in_assuming_owned_callbacks` out of
the crate root with its callback-ownership obligations explicit. Schema verification owns its read-only transaction and returns
snapshot evidence; never restore borrowed session/transaction views.
`run_atomic` owns disposition and consumes the intent phase before queue operations.
It uses Batter's SQLx foundation and only releases outputs after acknowledgement.
No raw owner extraction or legacy bridge is supported.
`PhasedJob` owns the entire native handler future: never expose a separately
cancellable scoped runner as the protected path. Work failure cannot bypass
finalization, and failed finalization cannot publish a successful completion.
The optional `settle_late` callback receives only a retained successful value
whose sole work failure is deadline expiry. Its opaque proposal is driven by
the existing kernel; accept recovery only after clean finalization and a native
authority recheck after future destruction. Default finalization stays strict.
Keep the private driver in one explicit state (ready payload, work, ordinary
finalization or late settlement), rather than independent payload/settlement
flags. Do not wrap callback futures before the kernel captures their destruction.
Do not infer application commit meaning or merge native completion persistence.
Native invocation termination still ends authority; do not finalize after it.
Private `job_phases` takes the whole `JobExecution` and an explicit reserve. Derive the
root from the absolute native deadline, never from the remaining budget; reuse
core `reserve_finalization`/`split_finalization` rather than new arithmetic.
Link cancellation only through the native invocation's exit hook, which owns
the root's authority: no guard, forwarding task or paired call, and no public
core constructor from a token. Reject services without an exit claim instead
of treating them as never ending. Keep `OperationError` to `JobFailure`
mapping in applications.
`test_support::HandlerInvocation` owns one `JobInvocationOwner` per execution
and never exposes it; it ends the invocation only after the handler future is
destroyed, on return and on destruction of its own future. Its deadline is one
instant shared by the services and the enforcement, set when execution starts,
and a result or panic counts only when observed strictly before it, as the
worker's acceptance rule states. Keep `HandlerExit` exhaustive and keep worker
classifications (`job.timeout_exceeded`, `job.handler_panic`, retries,
continuations, dead letters) out of it: the facility reports what the handler
did, not what the worker would persist. Progress writes merge like the queue
row, from the declared checkpoint and retained progress, which `with_progress`
validates as the row does, and are refused at the deadline; no lease exists, so
lease loss stays unrepresentable. `for_context` passes the declared context through unchanged
and rejects only what the queue row's own checks reject, a non-positive run
number or attempt; whether the identity names a leased row stays the handler's
concern. Do not add a second execution engine or configuration the worker does
not have.
The `native` module reexports the native packages themselves, never wrappers or
copies, so facade and direct paths keep one type identity. Reachability is not
ownership: keep `register_in` the protected path, keep the module documentation's
caller obligations current when native lifecycle APIs change, and never let a
native namespace become the documented way to run a worker. `native::test_support`
stays behind its own opt-in feature and out of the default graph; Docker
provisioning and teardown remain Runledger's. Adding a namespace never authorizes
changing a native runtime, storage, policy or lifecycle. `runledger-tui` is
binary-only and has no namespace.

## Common commands

`cargo test -p batter-runledger --locked`,
`cargo test -p batter-runledger --features test-support --locked` for the
handler drive and its doctest, and
`cargo clippy -p batter-runledger --all-targets --features test-support --locked -- -D warnings`.
The native packages live under `runledger/` in the shared workspace. Run
`scripts/check_runledger_workspace.py` to check actual Cargo source identity and
ownership direction. The native packages need no source pin, sibling checkout
or foundation patch.
Validate both feature branches together. `python3 scripts/check_single_facade_consumer.py`
executes the single-dependency consumer, and `python3 scripts/check_facade_features.py`
proves each namespace's reachability, isolation and identity. Publication is governed by the active
`batter-ddc` release task. Final acceptance includes root pinned-toolchain/live
gates locally and the same pinned-toolchain verification in CI.
