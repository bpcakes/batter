# HTTP and saturation metrics assessment

Owning Bead: `batter-ldq1`. Scope: automatic response-construction measurements,
named bulkheads and bounded gauge export.

`Bulkhead::named(capacity, name)` validates identity at construction and returns
the existing registration error. Capacity retains its existing validated type.
Existing constructors and execution methods remain available. Duplicate names
mean aggregation, not unique identity; invalid names cannot reach execution.
Overflow is an explicit bounded aggregate and never evicts admitted names.

There is no public active/waiting permit, completion marker or metric start/stop
pair. A private permit carries occupancy through async future destruction and
into blocking work. Waiting guards are created only by an actual pending native
acquisition. Clones share a single capacity registration; outstanding permits
retain it after the caller releases its bulkhead. The HTTP observer consumes
one pending measurement on response or destruction, and canonical assembly
owns observer placement. No body completion or remote receipt proof is claimed.

The shared catalog holds scalar schema only; HTTP routing/classification stays
in Axum and export stays in OTLP. The public route spelling validator proves
only the bounded spelling, not that a string came from a router. It is schema
inspection, not a public recording or routing capability. The existing recorder
escape hatch can still fabricate catalog-shaped observations and must not be
treated as authoritative evidence.

Adding `MetricKind::Gauge` requires exhaustive consumers to handle the new kind;
catalog and histogram arrays also grow. The changelog and item rustdoc carry
migrations. No deprecated shim is supplied: a two-kind or old-size catalog
would omit supported measurements. The source surface comparison is recorded
in [the surface record](../public-api-diff-2026-10-09/http-saturation-2026-11-09.txt); the enum and array type changes are also
checked manually because the surface walker does not compare signatures.

Facade selection has one spelling: `axum-metrics`. A weak `batter-axum?/metrics`
entry on `metrics` was rejected after execution: the feature resolver did not
build the adapter, but Cargo's dependency resolver still resolved and locked it
for `metrics`-only consumers (`cargo metadata`, consumer `Cargo.lock`), breaking
facade isolation. Selecting `axum` with `metrics` or `otlp` still compiles and
records no HTTP measurements. That pair is not a compile error because Cargo
unifies features across dependents; rejecting it would break valid graphs in
which unrelated dependencies select each feature. The omission is application
selection policy, stated at every feature listing, and the facade feature check
asserts that `batter-axum/metrics` resolves exactly when `axum-metrics` does.

Independent failure scenarios cover never-polled calls, cancellation while
queued, huge/small same-name capacities, overflow, concurrent handoffs, panic,
blocking continuation after caller cancellation, nested observers, sensitive
URI values, bounded templates and streaming bodies outliving construction.
Native full-catalog export and Docker read-back are additional evidence.
Actual executed results belong to the Bead; a fresh-agent consumer implementation
evaluation has not been executed. A focused independent design/code review checks
ownership and cardinality, not arbitrary recorder or remote-backend behavior.
