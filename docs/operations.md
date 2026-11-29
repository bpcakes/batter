# Operating an application built with Batter

This is a runbook for the intended operating contract. Example defaults are not
load-tested capacity recommendations.

The project targets Unix systems; Windows is unsupported and not planned.
Example shutdown listeners register SIGINT and SIGTERM directly. See
[platform scope](adr/007-unix-platform-scope.md).

## Startup

Install `batter::redacting_panic_hook()` with `std::panic::set_hook` as the
first statement of every binary's `main`, before argument parsing and
configuration loading, so that a panic while reading settings prints its
location and not their values. Parse and validate configuration without logging secrets. Acquire dependencies,
register finalizers, run migrations/schema checks through the application's
normal path, and perform readiness checks. Set readiness only when dependencies
and required initialization are complete. Each registered critical component
receives one `ComponentStartup` value and consumes `acknowledge_started` only
after actual initialization; the returned `RunningComponent` observes its running
phase and yields the `ComponentExit` proof the component future returns. Application approval consumes `UnapprovedSupervisor` and yields
`RunningSupervisor`; Ready is published only once the driver runs and every
component acknowledges. Canonical `Startup` performs this transition after
successful initialization. A composition root that deliberately selects
`without_readiness_approval` must consume `approve_readiness` after its additional
checks pass.
Keep `ShutdownHandle` at the composition root. Pass `LifecycleStatus` to probes
and waiters, `OperationAdmission` to request/operation entrypoints, and
`ShutdownSignal` to standalone shutdown observers. None of those projections can
request shutdown or approve readiness.
Do not create new transient operation contexts during drain. Existing components
observe `ShutdownSignal::cancelled()` while finishing; cleanup uses its separate
budget and an independent context when one is needed.

Registration is inert. Use ordinary awaited startup work before the supervisor.
On failure, explicitly drive all registered cleanup and retain the primary
failure plus cleanup results. The default HTTP example binds loopback only;
changing exposure, TLS, authentication, and proxy trust is an application decision.

All operational durations are capped at one year, including validated combined
phase budgets; zero is rejected except for drain/cancel phase durations. These
are misconfiguration guards, not useful production budget defaults. Choose
service budgets from actual latency/capacity requirements.

## Normal shutdown

Withdraw readiness and notify stop-admission/new-claim boundaries first. Let
already admitted work finish while pools/clients remain available. Escalate to
cooperative cancellation, then request abort and observe its completion within
the remaining configured phase. Inspect the complete ShutdownReport.

The example's allowance is 10 seconds drain, 2 seconds cancellation, 1 second
abort observation, 5 seconds cleanup work, and up to 1 additional second final
cleanup abort observation. Those are illustrative configuration values, not
measured latency expectations. Set any container/process-manager termination
grace above your chosen sum plus scheduling/export overhead.

Batter never calls process::exit or terminates the runtime for the caller. A
binary should surface unsuccessful shutdown as a nonzero exit, not "healthy"
termination. After panic/abort/unjoined direct tasks, finalizers are skipped
conservatively. A process supervisor should terminate/restart the process; do
not recycle it as a clean instance with possibly live hidden work.

Use `Supervisor::start` and retain its `RunningSupervisor` while the service is
intended to run. `shutdown` requests drain; cancelling that waiter does not stop
cleanup. Obtain an observer with `running.observer()` after `start` when another
owner may disappear; a shutdown control handle cannot create one. Dropping the last
owner requests drain automatically; keep the runtime alive to receive the report.

No shutdown contract can promise arbitrary async cleanup after SIGKILL, host
crash, or nonpreemptible code. A hard watchdog and durable reconciliation belong
outside this library. Do not use an outer timeout to discard the lifecycle
future and then report that cleanup ran.

## Telemetry and diagnostics

Install the application's tracing subscriber/exporters once in the binary.
Batter does not set global state. Current fields are static operation/component
names, outcome categories, elapsed milliseconds, attempt number, and delay.
Operation completion emits INFO for success/cancellation and WARN for returned
failure, deadline, or dropped execution, without requiring span-close logging.
HTTP observations separately record normalized method, matched route (or
`<unmatched>`), status, HTTP outcome, and latency. An HTTP 500 is a server error
even if constructing the response completed normally. Automatic fields omit
raw paths, query strings, headers, and error messages. Cleanup has its own span
and emits visible success/failure/skipped observations. Task failures emit WARN.
Scoped subscribers remain attached through future destruction as well as polling,
including task abort. No extra application-side cancellation wrapper is needed.
Each skipped finalizer produces one warning, including the first hook skipped
when the shared work budget is exhausted.
The opt-in `metrics` feature records bounded foundation outcome metrics through
the `metrics` 0.24 facade, re-exported as `batter::telemetry::metrics::facade`;
see that module for names, units, label domains and the series bound. For protected OTLP export, select facade feature `otlp`, prepare the endpoint,
service identity and schedule explicitly, then pass the prepared exporter with
`ScopedStartup` to `batter::service::start`. Core owns startup through cleanup
and final diagnostic settlement; application and diagnostic outcomes remain
separate. The reference application's `metrics-export` feature selects this
adapter using its own settings schema and deployment policy.

Other recorders can use the lower-level `batter::telemetry::metrics::install`
path. That path leaves aggregation bounds and final export ordering to the
application: flush only after awaiting driver completion, not readiness
`Stopped`. Neither recorder installation nor collector acknowledgement proves
remote durable storage. See the [adapter guide](../crates/batter-otlp/README.md).

Task/cleanup reports retain original errors. Use Display for aggregate counts;
Debug or source inspection may expose secrets. Route detailed diagnostics to a
trusted sink with redaction.

For `Origin::public_https`, an all-private DNS answer is an unsent connection
failure, with the existing `not_dispatched.connect_failed` label. Do not fall
back to an unrestricted origin on that failure. The policy never logs the
rejected addresses.

The outbound exchange (`batter::outbound_http`) adds no instrumentation of its own.
Record `Exchange::label()`, one of twelve stable values such as
`not_dispatched.connect_failed`, `unknown.deadline` or
`responded.body_too_large`, beside the application's own operation and provider
fields. The exchange's `Debug` and `Display` output never includes the URL,
query, header values or body, and the label is a fixed vocabulary, so the label
is safe in logs and as a metric label; a `Response` still holds the received
headers and body behind its accessors. The query string still reaches the
provider and any intermediary, and a reqwest client built by hand outside the
exchange formats the full URL, query included, into its errors. The exchange's
dependencies may still log certificate failures/names through
`rustls_platform_verifier`, and names, ClientHellos and certificates through
`rustls` when its `logging` feature is enabled elsewhere in the graph. Filter
those targets in the application logger when destination identities must stay
out of logs. The outbound transport no longer calls reqwest or hyper-util's
legacy client; their pool/destination logs do not arise on this path. See
[references](references.md#owned-outbound-http1-connections-2026-11-04).

Body storage the exchange allocates is zeroed before release; the
[contract](guarantees.md#outbound-provider-exchange) lists what falls outside
it. Size `ResponseLimit` for a brief peak below twice the limit, while growth
holds two allocations, and for a completed body keeping at most twice its length
until its last handle is released. Growth and the release of a large body copy or
wipe without yielding on the current thread, so a limit near the 64 MiB maximum
can delay that thread by tens of milliseconds. Swap, hibernation and core dumps
can still capture live bodies, so those remain host controls. Choose the smallest
limit required by the provider protocol; a tiny retained slice can retain the
whole backing allocation. The [capacity assessment](evidence/outbound-capacity-2026-11-11.md)
records executed connection, DNS-queue and scheduler measurements and explicitly
unverified deployment conditions.

Batter never installs, takes or replaces the process panic hook; Rust's default
hook prints every string payload. Each executable installs
`batter::redacting_panic_hook()` as the first statement of `main` instead. It
writes `a thread panicked at <file>:<line>:<column>; panic payload redacted` to
standard error and nothing else: no thread name, no backtrace whatever
`RUST_BACKTRACE` says, and no `RUST_BACKTRACE=1` note. Alert on `panicked at`;
the line's text is part of Batter's contract. A panic raised inside a dependency
reports that dependency's line, and an uncaught panic in `main` still exits with
status 101. The hook never waits for the `Stderr` lock, so at the process
descriptor limit, when it cannot duplicate standard error, it prints nothing for
that panic. A binary without the hook, a later or wrapping hook that formats
`PanicHookInfo` or the payload, Rust's own output for a panic in a child that
`std::process::Command` forks, and Tokio `JoinError` `Debug` and `Display` still
print payloads. Never put credentials in panic messages and do not claim library
span hygiene sanitizes the whole process.

Native Runledger separately redacts caught main-handler panics before turning
them into failures: `job.handler_panic` / `PANICKED` uses the fixed message
`Job handler panicked.` in queue, attempt, dead-letter and event records,
dead-letter logs and the main-handler settlement diagnostic. Panics remain
nonretryable. Runledger's observer, dead-letter-hook and task-join log events
also omit panic payloads, and its join failures keep them out of
`Error::source()` chains. Other callbacks' payloads remain in explicit report
fields such as `RuntimeCallbackFailure::Panicked { message, .. }`. None of this
redacts output from the process panic hook or application-created `JobFailure`
messages. Those
messages are persisted verbatim and may be logged or displayed; use deliberate
non-sensitive text, never interpolated error `Display`/`Debug` or credentials.

Keep user/account/job/request IDs out of metric labels. Trace correlation and
metric cardinality are different concerns. Persist only validated/versioned
correlation metadata across durable job boundaries; never serialize execution
cancellation or monotonic deadlines.

## Capacity and retries

Coordinate pool limits, admitted requests, Runledger worker concurrency,
maintenance work, and test harness budgets explicitly. The Bulkhead waiter queue
is not a memory limit. Prefer reject-at-capacity or an independently bounded
queue when overload must not accumulate waiters.

Size bulkheads used with `Bulkhead::run_blocking` together with the runtime's
`max_blocking_threads`: Tokio's blocking pool defaults to 512 threads followed
by an unbounded queue and is shared with `tokio::fs`, DNS resolution and other
`spawn_blocking` callers. Bulkhead capacity counts admitted closures, queued or
running, and reserves no thread. A closure that never returns holds its permit
and a pool thread for the life of the process; it is visible only as rising
`decision="overloaded"` counts or wait interruptions. An abandoned closure keeps
running through request completion, drain and dependent cleanup, and a retry
after `Abandoned` runs a second copy beside the first while capacity allows.
When `#[tokio::main]` returns, runtime destruction waits for started closures;
use `Runtime::shutdown_timeout` at the application root for a bounded exit,
which leaves them running. Prefer `Admission::Reject` here: `Wait` bounds
neither the number of waiters nor the memory their pending closures capture.

For finite process work, configure `with_process_capacity` and transfer any
dependency permit into its factory. A dropped result receipt must not free that
permit while work continues. Root admission closes at drain, while active scope
descendants consume the same capacity until forced cancellation. Expected
business denials belong in task values; task-level Err means process failure.

Rate limits, in-flight concurrency, and retries are separate budgets. Set one
retry owner, authorize replay, and preserve provider delays. For desynchronized
backoff use `execute_with_jitter` with independently seeded samples; replay a
fixed stream in tests. The default `execute` still uses deterministic backoff.
Use `execute_with_options` and a validated attempt maximum when one slow provider
call must stop before the total context expires; add equal jitter to those same
options when required. Attempt expiration is terminal, not replay permission.
Factory construction must not block, and non-yielding work can overrun the cap
before Batter regains control; if completion is selected before the timer is
observed, that late result can be accepted. The cap is cooperative, not a hard
wall-clock bound. No timeout result proves that a mutation can safely be repeated.

For provider calls through the outbound exchange, only `not_started.*` and
`not_dispatched.*` outcomes show that an attempt wrote nothing. Every
`unknown.*` outcome may have reached the provider, and its request can still
arrive after the outcome is returned: it needs reconciliation through the
provider's own lookup or idempotency protocol, tolerant of that late arrival,
before the operation is retried or a reservation is released. Treat an exchange
abandoned without an outcome the same way (no test abandons one). A
`responded.*` status can come from a load balancer or proxy, so an alert on
provider failures must read the application's interpretation, not the status
alone. The exchange keeps 50 ms of the caller's deadline free and refuses to
start with less than 100 ms left, so budgets near that floor end as
`not_started.deadline`, which a send with the same deadline returns again at
once. On macOS, a certificate check that blocks on network fetches can hold an
exchange past its deadline (source-inspected; nothing has executed there).

Reserve finalization time before starting work. Drive the shortened work context
then explicitly await the sibling finalization context, retaining both outcomes.
Do not wrap the pair in the work deadline or reuse a token cancelled when work
finished. The reserve neither ignores parent cancellation nor extends total time.

## Flags control plane (experimental)

### Migrate before deploying

Run `PooledStore::migrate` as a finite command under a login that is neither the
serving nor the operator login, before the build that needs it serves. A build
deployed ahead of its migration reports `LatestRead::SchemaBehind` in its status, reads
nothing and skips its heartbeat until the migration runs, each skip counted in
`RegisteredFlags::presence().skipped`, not `succeeded`; under
`Gate::Published` it never becomes ready.

Schema revision 2 assigns an immutable identity to each audit event. Apply the
migration first, then apply the updated serving, audited-write, catalog-read and fleet-read grants before
upgrading processes or the CLI. During a rolling upgrade, the new fleet reader
lists a Live process with a version-only heartbeat under `behind` until it
reports an accepted primary read with its event identity.

### Engage a kill switch

```sh
guard=$(batter-flags --output json show outbound_halt | jq -er .data.revision_guard) || exit 1
batter-flags kill outbound_halt engage --actor ops --reason "contain failures" --if-revision "$guard"
batter-flags fleet --write VERSION/UUID         # data.write_id from the write report
```

Exit 0 means the command succeeded, not that it wrote: read the report's
`outcome` (`written`, `written_undeclared` or `unchanged`). Exit 3 is a
precondition failure with nothing written. Exit 4 means the outcome is unknown.
Use the report's `data.proposed_write_id` with `batter-flags fleet --write VERSION/UUID`
to check for that exact event. Inspect `batter-flags history outbound_halt`
and the current revision before deciding whether a new write is appropriate. `fleet
--write VERSION/UUID` also exits 0 while the rollout is pending or no process is Live;
the change has reached every Live process only when `data.rollout.reached` is
`true`. A committed write notifies nobody: each process applies it at the
first refresh that starts after the commit. Before reading the rollout, allow
the longer of the poll interval and the refresh run budget, plus one more run
budget (derived from the serial schedule; no test measures it). The settings floor
(`FLAG_OUTBOUND_HALT=engaged` and a restart) engages the switch without the
store. Releasing a switch, even one the store already holds released, warns
with the number of Live processes whose settings floor keeps it engaged, counting only processes whose catalog declares the
switch; a process whose floor sample overflowed without listing it is counted
in a separate warning, as possibly engaged. If a signal interrupts this read,
the report retains the write outcome and warns that the count is unavailable.

### Change flags an invariant relates

A `set` after which a running declarer's processes would newly hold a flag
exits 3 with `refusal` `invariant_unmet`, listing each flag that would be held
and its invariant under `data.unmet`; nothing is written. Write the missing
flag first. A `both_or_none` pair, or two flags that require each other,
cannot change one strict write at a time: pass `--accept-invariant-hold` on
the first write, read the warning naming the held flag, then write the other
without it. `invariants_unjudged` (`data.catalogs`) has two causes, counted
apart and each named in the message: a running build's catalog is newer than
the command (`data.undecodable`), which upgrading `batter-flags` resolves, or
a catalog has more than four governing kill switches whose stored rows a
newer build wrote (`data.held_governors`), which only a write of those
switches from a build that reads them resolves; accept the hold only once the
fleet's holds are known. An accepted write reports the same counts under
`data.deferral.unjudged`. Invariant holds never refuse a `kill`, whose report
lists the flags engaging the switch newly holds; its revision, encoding and
coordinated-flip refusals still apply.

### Restore or fail over the flags database

After a point-in-time restore or a failover to an older head, state written
between the restored head and the version the fleet had applied is not
recovered. Running processes refuse the lower head (`Regressed`), keep serving
their pre-restore state and go stale; no write is refused for it.

An audited write makes the fleet converge only once the store knows what the
fleet has applied, and it learns that from heartbeats:

1. Wait at least one heartbeat interval after the restored database accepts
   connections, then run `batter-flags fleet` and confirm that Live processes
   report `control_plane` versions above the restored head. The restored
   presence rows hold restore-point versions until each process reports again.
   A write made before that is numbered one above the restored head, running
   processes refuse it as `Regressed`, and they keep serving their pre-restore
   state; write again once the reports are in.
2. Make an audited write (`kill` or `set` with `--if-revision` from
   the current `batter-flags show` report’s `data.revision_guard`). It is numbered above the highest version a Live
   control-plane process reports, so running processes apply the whole
   restored state at their next refresh without a restart.
3. If the command answers `unchanged`, the restored store already holds that
   state and nothing was written, so nothing converges. Make a change that
   does write: any audited write of any key carries the whole state to every
   process, for example setting a flag that is safe to move to another value
   and back.
4. Pass `data.write_id` from the acknowledged recovery write to `batter-flags fleet --write VERSION/UUID`. A write missing from the restored audit history returns `write_absent`, even when every Live process confirms a later write.

Versions therefore skip from the restored head to above the fleet; the counter
is never rebased. One write moves the counter by at most 1,000,000
(`MAX_VERSION_JUMP`): a report at or beyond that distance above the head is
ignored, so a process reporting a wild version can neither refuse a write nor
exhaust the counter, and a fleet genuinely that far ahead of a restored store
needs its processes restarted instead.

A process that restarts before that write serves its last-good file and then
accepts the restored head. Until someone writes, the fleet can so serve a mix
of pre-restore and restored state.

### Size the pool

Each process holds up to three flags sessions at once (refresh, heartbeat,
prune) on top of the application's peak. Exhaustion presents as `Stale` and
applies each switch's stale rule.

### Version the environment with the build

A process's settings floor, its environment class and its catalog travel with
its build: change them by deploying, and expect `batter-flags fleet --write`
to group processes by build, applied version and declared revision.

## Deployment prerequisites

Choose exposure, TLS, authentication, and service budgets from the consuming
application's requirements. Library verification records what this repository
executed; it does not replace application-specific operational evidence.
Registry publication remains a separate owner decision.

## Loading example settings

The HTTP example keeps loopback bind `127.0.0.1:3000`, request budget 2000 ms and
Bulkhead capacity 32. Set `BATTER_BIND`, `BATTER_REQUEST_TIMEOUT_MS` and
`BATTER_BULKHEAD_CAPACITY` explicitly to change them. `RUST_LOG` keeps the existing
`batter=info,http_service=info` default only when absent. Invalid or non-Unicode
values fail before resource acquisition, with static configuration diagnostics.

`BATTER_ENV_FILE` selects one optional literal dotenv file, limited to 64 KiB.
There is no default `.env` search. The selected file must exist and be readable;
unknown/duplicate/malformed entries fail even when environment values would
replace them. Environment overrides valid file structure; explicit in-memory
overrides are available to root callers/tests. The file cannot select another
file. Quote values containing spaces or `#`; dollar and backslash are literal.

For example, write these fake, local settings to a temporary file:

```text
BATTER_BIND=127.0.0.1:3000
BATTER_REQUEST_TIMEOUT_MS=5
BATTER_BULKHEAD_CAPACITY=1
RUST_LOG='info,batter=warn'
```

Run `BATTER_ENV_FILE=/path/to/file BATTER_REQUEST_TIMEOUT_MS=100 cargo run -p
batter --features axum --example http_service --locked`. The environment selects a 100 ms
response budget rather than the file's 5 ms budget; the demonstration `/work`
operation takes 25 ms. The selected capacity applies to actual concurrent work.
Response streaming remains outside this deadline.

The reference package's validated constructors have a larger application schema,
listed in its [README](../examples/reference-service/README.md). Its binary is the
serving root: `ServingSettings` requires an explicit database password, bearer
authentication and worker ID. Offline retirement instead consumes the distinct
database-only `MaintenanceSettings`, which permits an operator-selected
passwordless local TCP endpoint. Known serving variables in captured environment
are ignored by maintenance without being parsed, but its selected file and
overrides must contain only `DATABASE_URL`. Remove native PG* variables from the
process launch environment, select sslmode explicitly, and keep the environment
unchanged thereafter.
An environment `DATABASE_URL` outranks a selected file; unset it when the
operator-selected maintenance endpoint must come from that file.
Native connection option Debug/URL output and source-chain inspection may reveal
credentials. Automatic root formatting does not make those exposures redacted.
