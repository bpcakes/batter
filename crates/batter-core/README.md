# batter-core

An operational foundation for native Tokio backends: process ownership, explicit
cleanup, deadlines, cancellation, retries, concurrency admission, and tracing.
Application futures and errors stay concrete. HTTP support is a separate
`batter-axum` dependency; this crate has no Axum or SQLx dependency. The public
`batter` facade re-exports this implementation for source-compatible imports.

This crate follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Windows is unsupported and not planned.

`operation::PhasedOperation` owns work followed by outcome-aware finalization;
its callbacks cannot obtain the later context before the transition. Results
and failures are classified into opaque success or failed-report proofs.
`PhaseOutcome::classify` includes late interruption and destruction evidence.
Owner loss cancels work only; parent cancellation still interrupts both.
`CleanupSlot::acquire_semaphore` and `bind_udp` own native acquisition through
registration, without application async glue. Generic handle/finalizer pairing
belongs to `cleanup::low_level::acquire_pair`, whose caller owns that glue.
See the facade's `operation_budget` and `finite_command` examples. Manual
`OperationPhases` access and `CleanupSlot::register` remain lower-level paths.

`health` provides an ordinary supervised monitor with explicit timing policy and
cloneable read-only observations. Readers do no probes; stale or stopped writers
are unready. `readiness` exhaustively classifies those observations and combines
them with read-only lifecycle status into a `Ready` or `Unready(reason)` decision;
a healthy observation cannot inhabit a dependency-unready reason. See the
[usage example](../../docs/usage.md#sample-health-independently-of-http-traffic).

`settings` reads only caller-supplied pairs, literals or an explicit file path.
It does not search for `.env` or read the process environment. Application schemas
and native constructors stay at the composition root. See
[operations](../../docs/operations.md#loading-example-settings).

```rust
use batter_core::operation::OperationContext;
use std::time::Duration;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let context = batter_core::operation::OperationOwner::new(Duration::from_secs(2))?.into_context();
    let count = context.run("example.read", |_| async {
        Ok::<_, std::io::Error>(42)
    }).await?;
    assert_eq!(count, 42);
    Ok(())
}
```

The deadline can stop awaiting a future; it cannot establish rollback of an
external effect. Retry requires explicit replay authorization. `RetryOptions`
can cap each attempt inside the unchanged total context; attempt expiration is
terminal and does not itself authorize replay. Supervision owns registered tasks
and admitted finite work, not their arbitrary detached children. Cleanup requires
explicit driving, and its guarantees require a live runtime. Automatic
observations omit error contents; applications choose their subscriber.

When application-owned evidence establishes a final result before cancellable
cleanup finishes, `OperationContext::run_resolved` applies one synchronous typed
resolver before telemetry is finalized. The application remains responsible for
the evidence and any remote-effect claim; dropping the outer future cannot run
the resolver.

For adapters whose interruption still produces a value, such as an HTTP reply,
`operation::low_level::run_resolved_value` accepts one exhaustive
`ResolvedOutcome<T>` carrying classification and value together. The same core
boundary observes that outcome before returning the value, without a separate
storage slot. Classification remains caller policy; this lower-level seam does
not certify remote effects. Applications should prefer the supported adapter.

Adapter authors can wrap a future with `batter_core::telemetry::with_current_dispatch`
to retain the dispatcher captured at the call through polling and destruction.
Keep observations and nested spans inside that future; it does not capture or
enter the current span. The helper does not spawn
work, add `Send` or `'static` bounds, or make cancellation run asynchronous cleanup.

The opt-in `metrics` feature records bounded-cardinality outcome metrics for
operations, retries, admission, task exits, cleanup and shutdown through the
`metrics` 0.24 facade, re-exported as `batter_core::telemetry::metrics::facade`.
Pass the exporter's recorder to `telemetry::metrics::install` at the
application root; a recorder built on another `metrics` major version does not
compile there. Label
values come from closed vocabularies and fixed name tables, and Batter owns no
metric buffer, queue, retry or flush. See `telemetry::metrics` for the catalog.

From the workspace root:

```sh
cargo test -p batter-core --locked
cargo test -p batter-core --features metrics --locked
cargo test -p batter-core --doc --locked
```

The executable `startup::Startup` rustdoc shows a service handling a request
before shutdown. New composition should use `Startup::protected`, whose owned
async-closure initializer receives a `ProtectedStartupScope` exposing stage
metadata, direct cleanup reservation and sealed registration authority without
process start or cleanup extraction. The library boxes the initializer future;
its typed output, such as a bound address, arrives with the running owner from
`StartingSupervisor::finish_with_output`. Use `startup::ApplicationError` when `?`
combines unrelated errors. `Startup::scoped` keeps the lower-level caller-boxed
`StartupFuture` form.
Select `.with_unix_signals("signals")` when the startup owner should install
SIGTERM/SIGINT synchronously and retain reception through initialization,
handoff and supervised drain. Unselected startup preserves the native default.
`Startup::new` remains the lower-level compatibility path for callers needing
direct `&mut Supervisor` access. `finite_command` uses `command::Command` to retain finite work
and cleanup independently of borrowed waiters. Its executable root starts it with
`start_with_unix_signals`, which owns SIGTERM/SIGINT only while work can be
cancelled, and `CommandOwner::finish` moves the checked value out; helpers and
tests use `start_without_signals`. Its failure/interruption modes and
ownership limits are explained in [usage](../../docs/usage.md#finite-commands-and-owned-cleanup).

Version 0.0.1; Rust 1.100.0 minimum; the manifest targets crates.io. MIT licensed.

For typed initialization output and a readiness deadline, use
`service::start_with_readiness(startup, diagnostics, Some(absolute_deadline))`.
Its consuming `into_ready()` delivers `(ServiceOwner, output)` once, after all
readiness gates pass; failure retains full service/diagnostic completion.
`wait_ready()` on an owner or observer reports first-readiness history; use
`status().readiness()` for current state. Unit-output `service::start` is unchanged.
Match `RunningSupervisor::wait_outcome`, `shutdown_outcome`, or
`ServiceOutcome::shutdown_outcome` on the exhaustive `lifecycle::ShutdownOutcome`
to distinguish a clean stop after historical managed callback interruptions
(`CleanedUpAfterEarlierInterruptions` or `CleanupSkippedAfterEarlierInterruptions`)
from `Clean` and `Failed` without inspecting `ShutdownReport` fields.

`OperationContext::run_tracked` returns opaque `NotStarted` evidence when its
factory was not invoked, keeping that distinct from an interrupted invocation.
Use `child_until` for an absolute child deadline clamped to the parent; past
instants yield expired children. See their rustdoc examples for exhaustive
handling. Existing `run` retains its original error shape and precedence.
