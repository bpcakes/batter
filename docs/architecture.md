# Architecture

## Agent-only consumption

Batter's integration APIs are designed for autonomous coding agents. The
canonical path should make ownership, cancellation, joining, registration,
finalization, deadline relationships, and error retention follow from
library-driven execution and constrained interfaces. Repeated caller
obligations to reconstruct those protocols are design debt, even when they are
documented. This policy does not move application-specific protocols into the
foundation or claim that types can prove arbitrary remote effects.

For the canonical path, locally expressible invalid operational states are not
accepted as ordinary public inputs or compositions. Opaque validated witnesses,
consuming transitions, narrow capabilities, exhaustive outcomes and
library-ordered assembly should make common misuse fail at construction or not
type-check. Every new or materially changed public API follows the
[ADR-010 review](adr/010-agent-only-consumption.md#public-api-invalid-state-review);
escape hatches remain explicitly weaker rather than alternate spellings of the
protected path.

Examples are consumer contracts, and lower-level escape hatches must state the
obligations they leave with callers without appearing equivalent to the
protected path. Proposed design changes should be exercised with independent
failure scenarios and fresh-agent implementation or modification tasks. Review
quality and test volume alone are insufficient; absent recorded execution,
agent-usability evaluations remain proposed and unexecuted.

## A foundation of operational contracts

The workspace targets Unix backends. Windows is unsupported and not planned;
process and signal boundaries use native Unix semantics without non-Unix
fallbacks. [ADR-007](adr/007-unix-platform-scope.md) records this platform policy.

Batter's unit of reuse is an invariant: who owns this work, which deadline bounds
it, who observes its failure, and when may its dependencies close? It is not a
collection of wrappers around every dependency.

The root is a virtual Cargo workspace. The `batter` facade and its single
`batter-core` implementation, the `batter-axum`, `batter-sqlx`,
`batter-runledger`, `batter-runlimit` and `batter-otlp` adapters, `batter-test-support`
utilities, the standalone `batter-at-rest` crypto leaf and the standalone
`batter-outbound-http` provider-exchange leaf are ten Batter libraries. Four native
Runledger libraries and its operator TUI live under `runledger/`; five native
Runlimit libraries live under `runlimit/`.
`batter-example-postgres-lifecycle` is an unpublished executable package;
`batter-example-reference-service` owns native upstream compatibility probes.
Public functions accept native futures, concrete errors, and runtime
primitives. Only process/cleanup boundaries erase errors into BoxError, because
those boundaries aggregate heterogeneous component results.

```text
application composition root
  |-- native services / concrete constructors / domain errors
  |-- batter facade -> batter-core lifecycle + cleanup
  |                         operation + retry + admission + settings
  |     |-- opt-in at-rest -> standalone batter-at-rest leaf
  |     `-- opt-in outbound-http -> standalone batter-outbound-http leaf + its operation bridge
  |-- process panic hook installation (application-owned; batter::redacting_panic_hook constructs one)
  |-- native tracing subscriber and exporter selection (application-owned)
  |-- optional batter-otlp -> batter-core protected service completion + native SDK
  |-- optional batter-outbound-http -> owned TCP/TLS + low-level hyper HTTP/1 + ring rustls (no Batter dependency)
  |     `-- opt-in operation -> batter-core OperationContext deadline + cancellation
  |-- optional batter-axum -> batter-core + Axum / Tower
  |-- optional batter-sqlx -> batter-core + native SQLx PgPool / owned scopes
  |     `-- opt-in test-support -> external harness + generic test support
  |-- optional batter-runledger -> batter-core + batter-sqlx + native Runledger
  |     `-- opt-in test-support -> native PostgreSQL test support + worker-free handler drive
  |-- optional batter-runlimit -> batter-core + native Runlimit core
  |     |-- opt-in memory / postgres -> native storage and error bridges
  |     `-- opt-in axum -> batter-axum + native serving
  `-- reference tests -> batter-test-support + external postgres-test-harness
```

The facade's default feature set is empty, so an ordinary `batter` dependency
selects only `batter-core`. Applications opt into `batter::at_rest`,
`batter::outbound_http`, `batter::axum`, `batter::sqlx`, `batter::runledger`,
`batter::runlimit`, and `batter::test_support` explicitly. `runlimit-memory`,
`runlimit-postgres`, `runlimit-axum`, `runlimit-native-http`, `runlimit-native-axum`,
`runledger-test-support`, and `sqlx-test-support` forward the existing adapter
features; `runledger-test-support` also selects the Runledger adapter's
worker-free handler drive, and none adds facade-owned storage, HTTP, or fixture
implementations. The
facade re-exports the adapter types, preserving identity with direct adapter
imports, and the same features expose the native Runledger and Runlimit packages
themselves under explicitly native namespaces, so one dependency reaches them
without a direct declaration or a `[patch]` section. Reachability is not
ownership: the native namespaces are low-level paths whose caller obligations are
documented on each module, and the protected `register_in` and
`batter::runlimit::http` compositions are unchanged. See the [feature selection contract](integrations.md#facade-feature-selection)
and the [facade package guide](../crates/batter/README.md).

The foundation graph has Tokio, tokio-util, tracing, thiserror, and pin-project-lite.
The latter provides safe pin projection for a private, allocation-free tracing
context wrapper; it was already a transitive dependency. Axum/Serde belong to
the HTTP adapter package. SQLx belongs to the optional PostgreSQL adapter and examples. There is no TypeScript runtime,
algebraic-effect datatype, service locator, runtime-neutral abstraction, or
cyclic dependency on the user's reusable libraries.

`batter-test-support` depends on neither the foundation nor an adapter. Core
tests can use its generic scripts without pulling higher layers back into the
foundation. Cross-package fixtures belong in their application/example test
targets. Reusable pool/lease/template composition is opt-in under the SQLx
adapter test-support feature, selected by reference development dependencies.
The external harness retains provisioning and template-cache ownership. The
optional SQLx adapter owns opaque transaction and read-only snapshot scopes and
exposes connection disposition only through its low-level APIs; application
SQL, pools and policy remain native. It also executes an application-selected
migrator and then applies an application-declared manifest of managed routines
and triggers on the same lease, and verifies that set read-only at readiness
([ADR-013](adr/013-managed-database-objects.md)); the object source, migration
selection, ownership transfer and grants remain application-owned.
`migrate_and_apply_with` executes those application policies through opaque scoped
SQL before the managed transaction commits; native continuity and catalog checks
keep that callback inside the protected apply boundary. The implemented optional
`batter-runledger` adapter adds a phase-scoped atomic enqueue runner and schema
snapshots built on those SQLx scopes. It also translates owned native
preparation, initialization, stop clocks and complete settlement into managed
process ownership; native supervision and durable policy remain in Runledger.
The optional `batter-runlimit`
adapter owns quota-before-work execution, not a second limiter, and its
supervised PostgreSQL limiter construction registers the native expiry cleanup as
a periodic component rather than adding a cleanup engine. Its HTTP boundary
owns async authentication, one atomic native batch, body ordering and retained
quota facts; its opaque prepared service owns the required serving metadata.
Bulkhead bounds simultaneous work, including blocking closures run through
`run_blocking`, which keep their permit until they return; Runlimit accounts
usage over time. Neither
replaces the other. See
[ADR-006](adr/006-workspace-packages.md) and the
[Runledger integration contract](integrations.md#runledger-optional-native-lifecycle-adapter).

Each package declares its version, Rust minimum, and publication policy. The
ten Batter packages use 0.0.1, native Runledger uses 0.13.0, and native
Runlimit uses 0.4.0; all declare Rust 1.100.0 and restrict publication to crates.io.
The two examples remain unpublished. A shared workspace does not imply a
mandatory stack; the root lockfile and verification matrix remain shared.

## Three work lifetimes

**Operation lifetime:** ordinary composed futures, bounded by an OperationContext.
The context contains deadline and cancellation—not application dependencies or
an authentication principal. `run` creates a child scope, drives one future,
and notifies descendants when the scope ends. It does not supervise arbitrary
spawned descendants. Its static operation name is a telemetry convention.

**Process lifetime:** long-lived critical components registered with Supervisor.
Their factories are inert until run_until is polled. Factory invocation happens
inside the owned task, so factory panics are visible through JoinError. `start`
drives this coordinator independently of result waiters. Finite
startup checks are ordinary awaited calls before readiness, not critical loops.
All critical exits before drain are failures, even Ok. There is no automatic
restart and no ignored task-result path.

Optional bounded finite admission shares process ownership. Root submission
stops at drain; active scopes may admit descendants until forced cancellation.
Receipts carry results without owning cancellation or capacity. Successful
completions increment a counter; explicit `Fatal` task failures close admission
and initiate drain, retaining all failures in the bounded outstanding set. A
plain application error cannot be propagated into a drain with `?`. Expected domain
rejections are task values. This is not persistent scheduling or general fiber scope.

Recurring maintenance is process lifetime with a library-owned schedule.
`periodic::register_periodic_in` keeps one directly polled serial future per
component: Batter owns the immediate-first, missed-tick-skipping cadence, the
per-run deadline and cancellation lineage, the startup acknowledgement policy,
the stopping class and the bounded diagnostics, while the application owns only
the operation. Nothing is spawned per run, so invocations cannot overlap and
there is no second scheduler beside the supervisor. This is not durable
scheduling, a retry framework or a lease protocol.

**Durable lifetime:** work persisted in Runledger. Durable work must not inherit
an expiring HTTP cancellation token or serialize a Tokio Instant. Persist safe
correlation metadata and give each job its own policy. Runledger owns leasing,
retries, scheduling, recovery, and its own internal supervisor. A handler
registers `PhasedJob`, which derives its phases from its own invocation: the
worker's absolute deadline bounds them, and Runledger's invocation exit hook,
which holds the root's only cancellation authority, cancels them when the
invocation ends.

## HTTP observation ownership

The private `batter-axum/src/observation.rs` module owns the observation guard,
response facts and completion events. Its closure-based `observe_response`
entry composes with admission without importing `RequestPolicy` or lifecycle
state. Public middleware and `HttpObservationLevel` retain their crate-root paths.

The adapter separates response observation from admission/deadline policy, since
probes and rejected or unmatched requests still need observations. The observer
owns response facts, the first-poll dispatcher and a retained context span. Its
INFO span is optional diagnostics: filtering it must not erase event fields or
an available application parent. At first poll, `Span::or_current` selects the
HTTP span or current application span for execution and event parenting. A later
poll or destructor cannot substitute another request's ambient identity. HTTP
field recording targets only the original HTTP span, leaving application fields
untouched. Sink-specific filtering and formatting remain application-owned.

This uses native tracing handles and the foundation's existing dispatcher wrapper;
it introduces no identity service or second async ownership mechanism. Handler
unwinds follow the same dropped-response observation path and propagate normally.

The private `batter-axum/src/admitted.rs` module owns what handlers learn about
their admission. Admission records the request's operation context, the
identity generated by the operational wrapper that owns the request and the
interruption responder under a type that only the adapter can name. The public
`AdmittedRequest` extractor wraps that record without `Clone`, so request
extensions cannot hold it, and the shared renderer filter removes the record
at every application renderer boundary.

The interruption responder attaches private outcome evidence to the response it
renders. Admission consumes that evidence into one
`operation::low_level::ResolvedOutcome<Response>`, carrying the classification and
response together. `run_resolved_value` shares the core execution boundary and
observes that terminal value before returning the response. There is no separate
retained-response slot. A boundary rendering its own interruption creates no
handoff marker. Every stored synchronous renderer returns the private
`rendering::PolicyResponse`, whose constructor removes recycled interruption
evidence. This covers failure, browser, probe and fallback callbacks without a
cleanup step at each invocation site; the public interruption responder alone
adds a current handoff reason afterward. A discarded
rendering cannot classify another response, and an HTTP status alone is not
evidence of an interruption. See the [invalid-state assessment](evidence/api-assessments/http.md#explicit-http-completion-batter-q1jl).

The public `batter_axum::browser` namespace owns a separate synchronous HTTP
transport boundary: validated configured origins, strict named-cookie scanning,
fixed host-only cookie serialization, exact browser mutation signals, and
private-response headers with a typed referrer choice. The types consume
Axum/http headers but keep `cookie` and `url` implementation types private.
Credential parsing and meaning, principal construction, session persistence and
revocation, authorization, CORS/proxy trust, route selection, and application
wire errors remain in the composition root. A custom marker is always paired
with adapter-owned strict same-origin Fetch Metadata rather than relying on the
marker name to prove browser provenance. The Tokio foundation retains no HTTP or
browser dependency.

## Composition and readiness

`startup::Startup` owns an explicit native initializer from `start` through
failure cleanup or transfer to `RunningSupervisor`. The canonical
`Startup::protected` initializer is an owned async closure over
`ProtectedStartupScope`; the library boxes its future, which borrows the scope,
and its typed output travels only in the one-shot handoff with the running owner.
The lower-level forms take a caller-boxed future borrowing their scope. No
service registry or dependency graph is introduced. Reserve a
cleanup name before acquisition, then register the finalizer synchronously after
success. Register dependencies before dependents so teardown reverses the order.
Application stages and initialization/cleanup budgets remain explicit inputs.

The sole `StartingSupervisor` owns the running handoff. Its consuming `finish`
or `finish_with_output` transfers ownership into one future. Cancelling a borrowed
wait on that retained future leaves initialization running; dropping either the
original owner or the finish future requests drain. The startup
coordinator retains registered finalizers through failed-startup cleanup.
Observers retain outcomes without keeping a running owner alive. Initializer
construction, polling and destructor unwinds are caught separately; original
application failures and destructor panics coexist in the startup report.

By default, successful initialization consumes the application-readiness
decision and starts the existing owned driver. `without_readiness_approval`
changes the successful handoff type to `UnapprovedSupervisor`; the running owner
must consume `approve_readiness` to obtain `RunningSupervisor`. Registration
creates one non-cloneable
`ComponentStartup` for each critical component. The component observes shutdown
through that value during initialization, then consumes
`acknowledge_started()` after actual initialization and receives a
`RunningComponent` for its running phase, whose `stopped()` is the only source of
the `ComponentExit` proof the component future must return; `abandon()` supplies
it when drain is observed before initialization. A standalone signal cannot
acknowledge startup or produce the proof, repeated acknowledgement does not
type-check, and drain cannot be
reversed by a late acknowledgement or application approval.
The composition root retains `ShutdownHandle` only for shutdown requests. The
one-shot application-start approval remains paired with an unapproved driver
owner. Spawned ownership uses `UnapprovedSupervisor`; caller-owned execution uses
`UnapprovedDriver`, whose independently pinned inner future leaves the linear
outer approval owner movable after policy polls. The handle projects
`LifecycleStatus` for readiness probes
and waiters, `OperationAdmission` for readiness-gated transient contexts, and
`ShutdownSignal` for drain/cancellation observation. Policies cannot recover the
root mutations from those values. Managed components receive a separate private
coordinator capability paired with their registration rather than reaching
through the observer.
Canonical protected startup selects native SIGTERM/SIGINT ownership with
`with_unix_signals`; installation occurs synchronously before the owner returns,
and reception during initialization enters owned drain and cleanup. The lower-level
`register_signals` and `install_signals` paths remain for direct-supervisor
composition. Completed reception is retained through registration. Tokio's
process-wide signal handlers remain installed after listeners are dropped.

The [staged reference worker](../examples/reference-service/src/runtime.rs) uses
`batter_runledger::register_in` inside protected owned `Startup`, after dependency and schema
initialization. Registration consumes inert native preparation; native work starts
only under the process driver. The adapter maps native loop initialization to
component acknowledgement and exchanges the earliest native/parent stop clock.
Managed ownership retains complete native settlement outside the direct waiter;
Batter uses that evidence for its conservative dependent-cleanup decision. The
application needs no separate native join driver, termination gate or report
channel. Native supervision stays upstream, and settlement does not prove remote
server-session termination or arbitrary detached handler work stopped. Fresh
dependency health and application approval remain separate; this reference root
approves readiness after installing its delivery handler, while health and native
initialization remain independently required.
Its PostgreSQL pool is created with `batter_sqlx::pool_in` on a reserved startup
slot, so close ownership is registered before acquisition or schema work; its startup
failure is exposed as `ProtectedRuntimeStartupFailure` with the protected report
behind a fixed executable diagnostic. After handoff, generic running failures
remain `ShutdownFailure`; the application root exposes a separate
`RuntimePoolCleanupFailure` with typed report access if an otherwise successful
shutdown omitted its required pool cleanup record. Cleanup registration rejects
duplicate names before a report can be produced.

The lower-level `take_cleanup` pattern remains explicitly caller-driven. Its
caller cancellation can abandon asynchronous cleanup. Resources not yet
registered retain native Drop behavior even inside owned startup: reserve before
acquisition and avoid suspension between acquisition success and registration.
No async Drop, detached-child ownership or runtime-death guarantee is added.

At an executable boundary, use a redacted outer error whose source remains the
concrete inner failure. This keeps early startup errors inspectable without
printing their contents through `Result` termination. An unsuccessful owned
driver report must likewise remain an owned `ShutdownReport`; rebuilding an
`io::Error` from its `Display` text discards task and cleanup errors.
`check_shutdown` remains a compatibility classifier for deliberately raw
reports. The service examples use `wait_checked` or `shutdown_checked` to
classify completion at the library boundary and retain the original unsuccessful
report or coordinator JoinError.

## Dependency observation

`health::HealthMonitor` is one non-cloneable owner. Its canonical `register_in`
operation transfers that writer to an ordinary supervised run future and returns
only read access; direct `run` remains the lower-level driver. `HealthReader` clones retain the latest concrete result
and monotonic completion time without retaining writer ownership. A short private
mutex makes publication coherent; error destruction occurs outside it. Readers
compute freshness at each call, so an unscheduled owner cannot extend success.
The owner stops on drain, destroys its active future and invalidates readers.
Probe errors/timeouts are recoverable dependency states, while panics remain
critical component failures. There is no hidden task or service registry.

A composition with a continuous dependency probe registers a monitor during owned startup and passes only
its reader to the readiness route. The foundation `ReadinessEvaluator` samples
the cached dependency observation first, then any application conditions, and
lifecycle last; it never queries a dependency, and an observed drain overrides
the earlier samples. A broad
`HealthStatus` is exhaustively projected into `DependencyReadiness`, then combined
into `ReadinessDecision::Ready` or `Unready(ReadinessUnreadyReason)`. Dependency reasons
accept only `DependencyUnreadyReason`, so Healthy cannot be represented as a
failure. Application conditions are synchronous checks named by a validated
`ReadinessCondition`; they are asked only while the configured dependency is ready (or absent) and can
only narrow a ready decision to `Unready(ReadinessUnreadyReason::Condition)`.
`ReadinessEvaluator::lifecycle_only` and the adapter's matching
`ReadinessPolicy::lifecycle_only` constructor represent a process without a
continuous dependency monitor. They create no writer or task, retain the final
lifecycle read, and cannot remove a dependency from an existing evaluator.
The Axum adapter owns only HTTP status, response extensions and severity.
It exposes those conversions as `readiness_status` and
`default_readiness_level` so custom rendering and severity policy reuse the same
table without moving HTTP or tracing types into the foundation. The canonical
`HttpBoundary` probes accept an application renderer for the body and headers,
then apply that status and those extensions themselves, so the decision stays
foundation-owned and the probe outcome adapter-owned.
Acknowledging the monitor's initialization does not make an unknown dependency
healthy. Application timing policy and actual probe implementation stay in the
composition root.

## Shutdown state machine

The private `lifecycle/tasks.rs` module owns direct tasks and all join accounting.
The coordinator selects phases through narrow operations, never a raw `JoinSet`
or mutable record collection. Waiting for an exit consumes and records its join
in one poll before returning a shutdown cause; cancelling a pending wait cannot
lose a consumed result. Finishing transfers an owned summary and releases the
task collection before dependency cleanup, without claiming unjoined tasks have
terminated. Phase deadlines and conservative cleanup policy remain coordinator-owned.

`lifecycle/state.rs` owns readiness and admission facts. Every transition uses
the same mutex as finite-work admission, including the final Stopped transition.
Only a private method taking that mutex guard can publish the atomic readiness
snapshot. This keeps reads independent of an in-progress enqueue while making
Stopped irreversible. Other modules receive operations and a restricted enqueue
guard, never mutable fields. Startup history is named `driver_started`; it does
not claim that a completed driver is still running.

```text
Starting --driver + application approval + all ComponentStartup acknowledgements--> Ready
    \                     |
     `------request-------' --> Draining
                                  |
                      stop admission / new claims
                                  |
                       await drain allowance
                                  |
                      notify forced cancellation
                                  |
                     await cancellation allowance
                                  |
                    request abort; bounded join wait
                                  |
             clean task termination? ---- no --> report skipped finalizers
                        | yes
                 explicit LIFO teardown
                        |
                     Stopped + full report
```

Stopped means the coordinator finished, not that every future in the process was
proved dead. Read ShutdownReport. A successful report requires no task failure,
no requested abort, no unjoined task, and complete successful finalization.
Cooperative cancellation can still produce a successful report when tasks
return cleanly. External process exit policy belongs to the binary.

The owned driver separates work ownership from waiting. Last-owner drop requests
drain; cancelling an observer does not cancel cleanup. Its monitor observes the
coordinator and publishes a retained report or JoinError. `start` creates the
completion channel; only the monitor owns its sender. Completion observers come
from `RunningSupervisor`, so every observer has an owned driver publisher.
Shared readiness/admission state, root control, and its status/admission/signal
projections carry no completion channel.
Command, startup and process observers share one private snapshot-before-wait
mechanism while retaining distinct public outcome types and boundary-specific
runtime-loss diagnostics. Owned command completion has no observer: the sole
`CommandOwner` awaits its coordinator's `JoinHandle` directly, so runtime loss is
a `JoinError` rather than an observer panic, and only its consuming `finish`
moves the value out. Managed native observation remains separate because a
closed publisher returns its last settlement snapshot instead of fabricating a
terminal outcome or panicking.
The lower-level `run_until` and `CleanupStack::close` remain cancellation-fragile when driven
directly by callers. No guarantee survives termination of their Tokio runtime.

The supervisor holds a synchronous abandonment guard from construction, before
its application captures. Dropping an unstarted supervisor signals drain and
cancellation and wakes readiness waiters with Draining, without running any
factories/finalizers or publishing a report. `run_until` transfers that guard
into the caller-owned driver, including before its first poll. Actual startup
stays lazy. Shutdown distinguishes
unobserved task results from unfinished tasks: ready joins are harvested at phase
boundaries, and only unfinished tasks receive abort requests.

Directly registered components carry one of two library-owned stopping classes.
Ordinary components follow their cooperative drain protocol under the existing
forced-cancellation and abort/reap limits. Within this class, a `StopAtDrain`
periodic runner stops admission and destroys its active run when it observes
drain. Periodic support components keep running bounded work until the
coordinator closes support admission, which happens once ordinary direct work has been joined with
observed results, queued and active finite work and admitted descendants are
exhausted, and every retained managed outcome allows dependency cleanup.
`lifecycle/tasks.rs` therefore classifies owned tasks instead of counting them
together, and the drain phase observes native settlement rather than waiting for
support to stop first. Support components are excluded from the predicate they
await, and a boundary that is never reached closes support at the existing
forced-cancellation step. Support work is joined or destroyed before finalizers.
The two classes are deliberately not an application-managed token, join
protocol, arbitrary dependency graph or third shutdown timer.

The current policy deliberately skips dependent finalizers after panic, requested
abort, or unjoined direct tasks. This is conservative: aborting an Axum wrapper,
for example, is not proof that hidden connection work no longer owns a pool.
The caller gets explicit failure instead of a misleading clean shutdown.

## Explicit errors, not a universal error hierarchy

OperationError<E> differentiates returned E from cancellation/deadline. RetryError
retains E and the retry stop reason, including the previous E when interrupted
in backoff or a later attempt. The separate non-exhaustive RetryExecutionError
preserves those outcomes for opt-in execution and adds a per-attempt deadline
that remains distinct from expiration of the input total context. None can
classify an external commit outcome without application/protocol knowledge.

TaskRecord and CleanupRecord retain boxed original causes because heterogeneous
components meet there. Automatic telemetry logs only category/name/count fields.
A trusted sink may inspect causes, but HTTP serialization must use sanitized
application-owned mappings. See [security](../SECURITY.md).

Panic-time output belongs to the process hook, which Batter never installs.
`redacting_panic_hook` is a constructed value: the application root installs
it as the first statement of `main`, and it prints a location without reading
the payload, so retained payloads and redacted reports are not undone at panic
time. Payloads that Batter retains stay behind explicit fields.

Scoped tracing is an execution-lifetime concern, not just a polling concern.
A private wrapper restores the originating dispatcher during both polling and
destruction of Batter-owned futures, including their nested spans. Operations
and HTTP boundaries capture it on first poll; admitted finite work captures it
at submission. This requires no downstream wrapper, global subscriber, extra
task, or per-operation heap allocation. Tokio drops an unclaimed task output in
its harness or wherever the `JoinHandle` drops, outside that wrapper, so the
owned command coordinator returns its report in a private output guard that
captured the coordinator's dispatcher and span: a report nobody claims is
destroyed under them, while a claimed report belongs to its claimant. The guard
releases its captured span under that dispatcher on both paths.

Critical components, finite tasks and cleanup hooks use the native
`Span::or_current` fallback when their INFO task span is disabled. Select this
context before spawning or enqueueing; retaining the dispatcher alone cannot
preserve an enabled application parent across a task boundary. Finite admission
performs both span creation and fallback lookup outside its transition lock,
since either can call application subscriber code.

`batter::telemetry::with_current_dispatch` exposes this behavior as an opaque
future for adapter authors. It captures the current dispatcher when called and
protects both inner polling and destruction. It does not capture or enter the
current span; instrument the inner future when needed. The Axum adapter calls it inside
its async boundary, preserving the existing first-poll capture. Observations and
nested spans must live inside the protected future. This seam introduces no
task ownership, cancellation shielding, global subscriber, or runtime abstraction.

## Explicit settings

`settings` reads only caller-supplied pairs, literals or an explicit file path.
It parses bounded integers and durations, and redacts Display/Debug for secrets
and static diagnostic wrappers. It does not search for `.env`, read the process
environment, or own application field names. HTTP and reference roots keep their
schemas and pass validated values into native constructors. See
[guarantees](guarantees.md#explicit-settings-and-redacted-diagnostics).

Purpose is represented where it is known. Batter and its adapters own opaque
validated operational values such as capacities and response-construction
budgets. An application root owns concrete command schemas and creates a
non-cloneable inert preparation containing only the capabilities admitted to
that command. Serving entrypoints consume the serving preparation; maintenance
has a separate database-only preparation and no promotion path. A generic mode
parameter, `Validated<T, Mode>` wrapper, DI container, or foundation-owned
application schema would carry less evidence: Batter cannot know which remote
credentials, worker identity, or routes a particular application requires.
The reference application is the executable contract for this division.

## Why there is no resource graph yet

Explicit constructors and cleanup ordering are easier to inspect than an
unproven generic DI graph. Shared immutable services can use normal Arc ownership.
Use narrow dependencies or Axum FromRef in applications. Do not pass a giant
AppContext merely to avoid constructor arguments. Add construction machinery
only after repeated real applications demonstrate that it simplifies—not hides—
resource ownership and partial-failure behavior.

## Outbound provider exchange ownership

`Origin::public_https` retains a public-address policy on the origin and filters
DNS candidates before the existing bounded dialer; no preflight/re-resolution
gap exists. Ordinary `Origin::https` still supports private services. See the
[public-destination contract](../crates/batter-outbound-http/README.md#public-destinations).

`batter-outbound-http` owns each outbound exchange's TCP/TLS connection and
low-level hyper HTTP/1 driver inside the exchange future. No pool or spawned
writer can advance a request while that future is unpolled. The final
cancellation/deadline gate is immediately before synchronous `send_request`;
transport writes are gated again, including below TLS. Available responses may
still be read after stopping without permitting more writes. Each exchange
pays fresh connection setup. `NotStarted` and `NotDispatched` follow owned
pre-handoff phases, with no dependency on hyper-util error classification or
silent resend behavior. See [guarantees](guarantees.md#outbound-provider-exchange).

`send_decided` and `send_decided_in` place an application decision between
setup and that gate, inside the same future (`batter-0naj.1`). The decision is
invoked only after setup succeeds and is polled with the idle connection. An
end that the exchange's own idle read returned before the verdict yields
`AllowedUnsent(ConnectionEnded)` with no request bytes at the peer; a refusal
in the same situation is `Refused`. A stop that is ready when an allow verdict
arrives outranks the end: the outcome is then `AllowedUnsent` with the stop's
reason. An allow verdict that arrives with no stop ready while the connection
is still running is handed off (`Unknown` or `Responded`), never reported unsent. While the
connection runs, no stop is ready and the task has no cooperative budget left,
the exchange yields instead of asking the decision; while the decision is
pending the stops are read through the gate, not only through Tokio's
budget-checked timer. Tokio's read mechanics are recorded in
[the outbound references](references/outbound-http.md). Only synchronous checks follow an allow verdict, and
the exchange keeps the decision's scope and the completed decision future
until right after the handoff, then ends the scope before destroying the
future.
`DecidedExchange` reports where the attempt stopped.
Its unsent outcomes rest on `send_request` never having been called. The
decision's meaning, side effects and fences stay with the application.

The same owner drives bounded address fallback before TLS: at most two TCP
candidates can be active under one setup deadline, and losing candidates are
dropped before the single selected connection receives an HTTP request.

Response bodies accumulate in a private buffer whose every allocation is zeroed
before release, including partial bodies and allocations replaced by growth. A
complete body gives that buffer to `Bytes`, so its last clone or slice wipes it.
Upstream transport buffers and caller copies stay outside that guarantee.

The fixed rustls configuration keeps explicit *ring*, TLS 1.3/1.2,
`http/1.1` ALPN and the operating system verifier for HTTPS. Loopback HTTP does
not load trust roots. Only the optional `operation` bridge depends on
batter-core; the facade selects that bridge through `outbound-http`. Public
request signatures and exhaustive outcome variants are unchanged. Application
code retains provider meaning, replay, idempotency, fences and reconciliation.
The package remains experimental under ADR-014/015. Execution evidence and
platform limitations are recorded in `batter-u387`.

## Native Runlimit workspace ownership

Five native packages under `runlimit/` share source and validation with Batter,
while retaining policy, quota/attempt persistence, migrations and transport-helper
ownership. None depends on Batter. `batter-runlimit` remains the optional operational
adapter; the facade default graph still excludes native backends. See
[ADR-012](adr/012-native-runlimit-workspace.md).
