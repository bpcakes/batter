# Architecture

Batter's unit of reuse is an operational invariant—who owns work, which deadline
bounds it, who observes its failure, and when dependencies may close—rather than
wrappers around application types. Public APIs are designed for coding-agent
consumers ([ADR-010](adr/010-agent-only-consumption.md)) on Unix systems
([ADR-007](adr/007-unix-platform-scope.md)). Item-level contracts live in
rustdoc and executable examples/tests.

## Package and dependency graph

The root is a virtual Cargo workspace. Applications depend on the `batter`
facade (whose default graph selects only `batter-core`) or direct adapter
packages. Adapters depend on `batter-core` and upstream libraries, never on the
facade; native `runledger/` and `runlimit/` packages never depend on `batter`.

```text
application composition root
  |-- native services / concrete constructors / domain errors
  |-- process panic hook (application-installed via batter::redacting_panic_hook)
  |-- native tracing subscriber selection (application-owned)
  |-- batter facade -> batter-core (lifecycle, startup, command, periodic,
  |                                 operation, retry, admission, health,
  |                                 readiness, cleanup, settings, telemetry)
  |-- opt-in leaves:
  |     |-- batter-at-rest (standalone envelope crypto + HMAC; zero Batter deps)
  |     `-- batter-outbound-http (owned TCP/TLS + HTTP/1.1 send-once exchange;
  |                               opt-in `operation` -> batter-core)
  `-- opt-in operational adapters:
        |-- batter-otlp -> batter-core service completion + OTLP metrics export
        |-- batter-axum -> batter-core + Axum / Tower boundary & browser policy
        |-- batter-sqlx -> batter-core + SQLx 0.9 pools, atomic/snapshot scopes,
        |                  managed routines/triggers, read-only verification
        |-- batter-runledger -> batter-core + batter-sqlx + native runledger-*
        `-- batter-runlimit -> batter-core + native runlimit-* (+ optional axum)
```

Facade features also re-export the native Runledger and Runlimit crates under
explicit `native` / `native_transport` modules for single-dependency reachability
([ADR-006](adr/006-workspace-packages.md), [ADR-011](adr/011-native-runledger-workspace.md),
[ADR-012](adr/012-native-runlimit-workspace.md)). Reachability does not transfer
ownership: caller-controlled native paths carry explicit obligations documented
on their modules, distinct from `batter-runledger::register_in` and
`batter-runlimit::http`.

## Three work lifetimes

1. **Operation lifetime (`batter_core::operation`)**: transient composed futures
   bounded by an `OperationContext` (monotonic deadline + downward cancellation).
   `OperationOwner` holds exclusive cancellation authority; `OperationContext`
   clones share execution/observation only. `run` cancels its child scope on
   exit or drop but cannot join arbitrary spawned tasks. `OperationPhases`
   splits a budget into work and reserved finalization phases.
2. **Process lifetime (`batter_core::lifecycle`, `startup`, `periodic`, `command`)**:
   - `Startup` runs initialization, drives LIFO cleanup on partial failure, and
     hands off once to `RunningSupervisor` (or `UnapprovedSupervisor` when
     readiness approval is deferred).
   - `Supervisor` owns critical components (which must consume `ComponentStartup`
     to return a `ComponentExit` proof), `periodic` serial maintenance tasks
     (`StopAtDrain` vs support components that outlive ordinary drain), and
     bounded finite tasks (where only `Fatal` triggers drain).
   - `Command` owns a single finite process operation and its cleanup
     independently of caller waiter cancellation.
3. **Durable lifetime (`runledger/`, `batter-runledger`)**: PostgreSQL-backed
   jobs and workflows ([ADR-011](adr/011-native-runledger-workspace.md)). Durable
   jobs never inherit transient HTTP deadlines; `PhasedJob` derives
   `OperationPhases` from each leased `JobExecution` deadline and links them to
   the worker's invocation exit hook.

## Shutdown state machine and cleanup

```text
Starting --driver + app approval + all ComponentStartup acks--> Ready
    \                       |
     `-------request--------' --> Draining (stop admission & new claims)
                                    |
                          await drain allowance
                                    |
                         notify forced cancellation
                                    |
                        await cancellation allowance
                                    |
                       request abort; bounded join wait
                                    |
                clean task termination? ---- no --> skip dependent finalizers
                           | yes
                    explicit LIFO teardown
                           |
                        Stopped + ShutdownReport
```

`Stopped` means the coordinator finished, not that detached tasks or remote
sessions died. Ready task joins are harvested before escalation so completed
tasks are never misreported as aborted. Dependent finalizers are skipped after a
panic, requested abort, or unjoined direct task ([ADR-002](adr/002-lifetimes-and-cleanup.md)).
Completion observers retain outcomes independently of waiter cancellation while
the Tokio runtime remains alive.

## Readiness and dependency health

`HealthMonitor` owns sequential bounded sampling and publishes timestamped
snapshots to `HealthReader` clones; freshness is evaluated on read so stalled
samplers expire automatically. `ReadinessEvaluator` reads dependency health
first, synchronous narrowing `ReadinessCondition`s second, and lifecycle state
last so drain always overrides earlier reads.

## Adapter boundaries

- **Inbound HTTP (`batter-axum`)**: `HttpBoundary` seals route-inventory
  validation, per-group deadlines and browser credential gates, probe status
  enforcement outside admission, and fallback exclusivity into `AssembledHttp`,
  consumed only by supervisor registration or `InProcessClient`
  ([ADR-008](adr/008-http-transport-ownership.md), [ADR-009](adr/009-http-lifetime-observations.md)).
- **PostgreSQL (`batter-sqlx`)**: `pool_in` registers pool closure before
  returning `PgProfiledPool` with mandatory four-timeout `PgSessionProfile`s.
  `run_atomic*` withholds provisional outputs until `COMMIT` is acknowledged and
  surfaces unconfirmed commits explicitly. `PgLease::migrate_and_apply*` runs
  application migrations followed by revision-fenced managed routines and
  triggers on one locked lease, paired with read-only `verification`
  ([ADR-013](adr/013-managed-database-objects.md)).
- **Outbound HTTP (`batter-outbound-http`)**: one fresh TCP/TLS connection and
  non-spawned low-level HTTP/1.1 driver per exchange, gated before
  `send_request` and on transport writes above and below TLS, with an optional
  pre-handoff application decision (`send_decided` / `send_decided_in`,
  `DecidedExchange`), zeroized response-body buffers, and exhaustive `Exchange`
  evidence ([ADR-015](adr/015-outbound-transport-evidence.md)). Provider
  semantics, idempotency, fences, and replay stay in the application.
- **Errors, telemetry, and panics ([ADR-005](adr/005-errors-and-telemetry.md), [ADR-014](adr/014-reuse-after-two-consumers.md), [SECURITY.md](../SECURITY.md))**:
  domain errors stay concrete; lifecycle/cleanup reports box heterogeneous
  causes behind explicit fields with redacted `Debug`/`Display`. `with_current_dispatch`
  restores the originating `tracing` dispatcher across polling and destruction
  without heap allocation. Applications install `redacting_panic_hook` at
  `main` entry; Batter never installs global hooks or subscribers.
