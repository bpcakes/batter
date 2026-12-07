# HTTP and bulkhead measurements

With facade feature `axum-metrics` (add `otlp` for protected export), protected
HTTP assembly records response-construction measurements automatically.
Direct-package consumers select `batter-axum/metrics`. Selecting `axum` with
`metrics` or `otlp` but without `axum-metrics` records bulkhead and foundation
measurements only; the composite exists because Cargo still resolves and locks
an optional package named by a weak `?/` feature. No recorder or exporter
is installed implicitly. The protected OTLP service path installs its recorder
before startup; custom recorders use the lower-level metrics installation API.

| Metric | Kind | Labels |
| --- | --- | --- |
| `batter_http_response_constructions_total` | counter | `route`, `result` |
| `batter_http_response_construction_duration_seconds` | histogram | `method`, `route` |
| `batter_http_response_constructions_active` | gauge | `route` |
| `batter_bulkhead_capacity` | gauge | `bulkhead` |
| `batter_bulkhead_occupied` | gauge | `bulkhead` |
| `batter_bulkhead_waiters` | gauge | `bulkhead` |
| `batter_bulkhead_wait_duration_seconds` | histogram | `bulkhead` |
| `batter_bulkhead_decisions_total` | counter | `bulkhead`, `decision` |

HTTP `result` is `1xx`, `2xx`, `3xx`, `4xx`, `5xx`, `other`, `dropped` or
`panicked`. A 500 response counts as `5xx` even when constructing it succeeded.
The histogram's count supplies method-specific request volume; the terminal
counter supplies status classes by route. These separate label sets preserve
the bounded export budget. Active construction aggregates methods per route.

The one outer observer starts on first poll and ends when it receives a
response, or when its future is destroyed. Duration includes cancelled and
panicking boundaries. Returning a streaming body ends construction; neither
body completion nor client receipt is measured. Nested observers do not count
again. Probes, rejections and unmatched paths remain observable outside
application handlers. Tracing filtering does not disable metrics.

Only router-provided templates become route labels. There are 64 process-wide,
write-once template slots, each at most 96 ASCII alphanumeric or `/._-{}*:`
bytes. Missing templates use `<unmatched>`, unsupported spellings use
`<invalid>`, and excess templates use `<overflow>`. No request URI, query,
header, user identifier or error text is substituted. Coalescing increments
`batter_metric_labels_coalesced_total{domain="http_route",reason=...}`.
Extension methods share `OTHER`; the other methods have a closed vocabulary.

Name independent bulkheads at construction:

```rust
use batter::admission::{Bulkhead, BulkheadCapacity};
let provider = Bulkhead::named(BulkheadCapacity::new(8)?, "provider")?;
// Use provider.run(...) or provider.run_blocking(...); no metric pairing is needed.
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Bulkhead::new(capacity)` remains supported and uses `unnamed`. Names follow
the existing 1–96-byte component vocabulary and invalid names fail construction.
At most 64 distinct names retain their own series; excess names aggregate under
`<overflow>`. Independent bulkheads sharing a name aggregate their capacity and
work. Clones share one capacity contribution. The existing unlabelled-by-name
`batter_admission_decisions_total` remains unchanged.

Bulkhead construction and unpolled calls record nothing. The first polled call
registers capacity, which remains until the last bulkhead clone or owned work
releases that registration. Capacity includes closed but still-owned bulkheads;
closed admission is visible in the decision counter. Occupancy follows the
private permit through complete future or blocking-closure destruction. A caller
timeout does not retire a still-running blocking closure. Waiter counting starts
only when native acquisition first returns `Pending`, and ends on resolution,
cancellation or destruction; immediately ready acquisitions record no wait duration.
Tokio may also return `Pending` to yield its cooperative budget, so these
measurements are pending-acquisition evidence, not a semaphore-queue inspection.
Waiters remain unbounded by `Admission::Wait`; measuring them adds no queue limit.

Bulkhead totals use exact integer accounting and serialize snapshot publication,
outside admission locks. Conversion to a floating-point gauge may round enormous
values, but cannot accumulate subtraction drift. Occupancy retires immediately
before native permit release so a woken successor cannot publish artificial
over-capacity. Snapshots describe lifecycle transitions, not an atomic inspection
of all semaphores or all gauge instruments together.

Each call obtains the current recorder; its outstanding guards retain the same
handles through destruction, including on blocking threads. Later installation
therefore works after an earlier no-op call. Lower-level scoped recorders receive
last-observed process-wide snapshots for a name, not recorder-isolated accounting;
switching scopes can leave an old recorder's snapshot stale. The protected path
uses one process recorder. Custom recorders that block, panic or synchronously
re-enter the same metric publication are outside the diagnostic contract.

Only catalog-approved gauges pass the OTLP guard. Every catalog series, including
maximum-length names/templates and placeholders, is covered by the native
aggregation and protobuf payload test; it asserts no SDK overflow and preserves
the existing half-of-2-MiB headroom. Application-defined metrics remain excluded.
The Docker VictoriaMetrics acceptance producer uses the backend's test-only
`/internal/force_flush` endpoint before querying stored held-work gauges, then
queries their return to zero and an HTTP 5xx counter. Flush makes ingestion
searchable; the read-back values, not the flush response, establish the assertions.
Platform/backend execution evidence is recorded in Bead `batter-ldq1`.
