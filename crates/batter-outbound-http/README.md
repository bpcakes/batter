# batter-outbound-http

Send-once outbound HTTP exchange with exhaustive transport evidence. This
experimental 0.0.1 package targets Unix, including Linux and macOS. Its tests
had Linux and local macOS evidence in `batter-8e8r` before the owned-connection
implementation, which `batter-u387` verified; the package's suites have since
run locally on macOS arm64 for `batter-0naj.1` (from 2026-11-30). No hosted macOS run
is claimed.

A provider call can fail in a way that leaves the caller unsure whether the
provider received the request. This package owns the transport part of that
question and nothing above it: it builds the HTTP client itself, sends each
prepared request once under the caller's deadline, reads the response body under
a byte limit within the same deadline, and returns one exhaustive `Exchange`.
What a status or a body means stays with the application.

```rust
use batter_outbound_http::{
    Body, Client, ConnectTimeout, Exchange, Origin, ResponseLimit,
    http::{HeaderName, HeaderValue, Method, StatusCode},
};
use std::time::Duration;

async fn example(token: &str) -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new(
        Origin::https("https://provider.example")?,
        ConnectTimeout::new(Duration::from_secs(5))?,
    )?;
    let request = client
        .request(Method::POST, ["v1", "effects"])
        .header(HeaderName::from_static("authorization"), HeaderValue::from_str(token)?)
        .json(&serde_json::json!({ "effect": "example" }))
        .prepare()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    match request.send(deadline, ResponseLimit::new(64 * 1024)?).await {
        // Provably unsent: the application may release its own dispatch fence.
        Exchange::NotStarted(_) | Exchange::NotDispatched(_) => {}
        // The provider may have acted: keep the fence and reconcile later.
        Exchange::Unknown(_) => {}
        // What a status and body mean is provider policy, decided here.
        Exchange::Responded(response) => match (response.status(), response.body()) {
            (StatusCode::OK, Body::Complete(_bytes)) => {}
            _ => {}
        },
    }
    Ok(())
}
```

The crate-level rustdoc compiles this example, and the `send_in` rustdoc compiles
its `operation` variant. The `send_decided` and `send_decided_in` rustdoc compile
the [decided form](#asking-a-decision-before-handoff). Through the facade, select feature `outbound-http` and use
`batter::outbound_http`; the facade's `outbound_exchange` example runs a complete
consumer against a local fixture.

## Public destinations

Use `Origin::public_https("https://provider.example")` when a client must not
connect to private or local addresses. The origin retains the policy through
cloning and request preparation. Non-public literal IPs fail construction;
DNS answers are filtered immediately before TCP setup, and only those same
addresses are dialed. An answer with no allowed addresses fails as
`NotDispatched(ConnectFailure::Failed)`. Mixed answers retain allowed addresses
in their original order and use the existing bounded fallback.

The conservative filter excludes local, private, shared, documentation,
benchmarking, multicast, reserved and translation ranges. Special-purpose
AS112 and AMT blocks are also excluded: 192.31.196.0/24, 192.52.193.0/24 and
192.175.48.0/24. IPv6 is restricted to ordinary 2000::/3 unicast, excluding
2001::/23, 2001:db8::/32, 2002::/16, AS112 2620:4f:8000::/48 and 3fff::/20.
These exclusions include globally reachable special-purpose ranges.
This is an address policy, not a guarantee about OS routing, NAT,
remote ownership, or trust. Applications still choose permitted hostnames and
control their network and trust store. `Origin::https` remains available for
intentionally private HTTPS services; `Origin::loopback` is unchanged.

## Outcomes

| Outcome | Reasons and `label()` | What this attempt established |
| --- | --- | --- |
| `NotStarted` | `reason()`: `DeadlineTooClose` (`not_started.deadline`), `Cancelled` (`not_started.cancelled`) | The request was never handed to an HTTP connection. |
| `NotDispatched` | `failure()`: `TimedOut` (`not_dispatched.connect_timeout`), `Failed` (`not_dispatched.connect_failed`) | Connection establishment failed, so no request bytes were written. |
| `Unknown` | `Deadline` (`unknown.deadline`), `Cancelled` (`unknown.cancelled`), `Transport` (`unknown.transport`) | The request may have reached the peer, and no response head that the HTTP client accepted arrived. The request may also still reach the peer after this outcome is returned. |
| `Responded` | `Body::Complete` (`responded`), `TooLarge` (`responded.body_too_large`), `Failed(Deadline)` (`responded.body_deadline`), `Failed(Cancelled)` (`responded.body_cancelled`), `Failed(Transport)` (`responded.body_transport`) | A response head arrived. Its status is kept even when the body then fails. |

`Exchange` is exhaustive and `#[must_use]`, so a `match` needs no wildcard arm
that could absorb a later variant; a wildcard arm still compiles, and only a
consumer-side lint such as `clippy::wildcard_enum_match_arm` forbids one.
`proves_unsent()` is true only for `NotStarted` and `NotDispatched`, and only for
this attempt: it says nothing about earlier attempts or other requests in the
same operation. Only this package produces those two outcomes: their payloads
have no public constructor and are not `Clone` (a `compile_fail` doctest rejects
a hand-built `NotStarted`), so code that wraps an exchange cannot turn an
interruption into proof that nothing was sent. Read them through
`NotStarted::reason()` and `NotDispatched::failure()`, for example
`Exchange::NotDispatched(failure) if failure.failure() == ConnectFailure::Failed`.
`Unknown` stays constructible: it is the conservative value for an exchange that
a wrapper lost. Retrying with the same expired deadline or cancelled context
returns `NotStarted` again at once: of the two unsent outcomes, retry
only a `NotDispatched`, with a backoff and a fresh budget check. A status line
can come from an intermediary such as a load balancer, so `Responded` does not
show that the provider processed, accepted or refused the request. A 3xx is
returned as a response, never followed.

## The fixed client

`Client::new(origin, connect_timeout)` is the only constructor. A client fixes
one validated origin and shares only its TLS configuration when cloned. Every
exchange opens a fresh TCP connection, performs TLS for HTTPS, and uses hyper's
low-level HTTP/1 connection API. The exchange future drives that connection
itself; it never spawns a connection driver or writer. There is no pool,
connection reuse, resend, redirect, proxy lookup or content decoder. Every call
therefore pays connection and TLS setup. Feature unification with another
client's HTTP/2 or gzip support cannot change this transport.

Hostname setup resolves addresses explicitly. The first resolved family starts
first; the other family starts after at most 300 ms, or half the remaining setup
budget when shorter. An outright family failure starts the alternative at once.
Within each family the remaining budget is shared across its addresses, with a
one-second minimum per candidate capped by the shared deadline. Long answer
lists cannot reduce attempts to tens of milliseconds. A stalled address can
consume a shorter family budget; not every answer is guaranteed an attempt. At most
two TCP attempts run together, both inside the exchange future, and losing
sockets are dropped before TLS or HTTP handoff. This is address fallback, not
HTTP replay. Controlled connection futures cover stalled addresses and families;
live dual-stack routing has not been exercised.

TLS keeps the explicit *ring* provider, TLS 1.3 and 1.2 only, ALPN `http/1.1`,
and the operating system verifier for HTTPS. Loopback HTTP clients use an empty
root store and never read the host certificate store. On Linux, HTTPS client
construction loads the host store (`SSL_CERT_FILE`/`SSL_CERT_DIR`); an empty
store returns `ClientError::Build`. On macOS, the platform verifier runs during
the handshake. No process-default provider is installed or needed here. Other
crates using default-provider rustls builders still need application-owned
configuration when their graph enables both providers.

`Origin::https` accepts `https://host` or `https://host:port` with an optional
trailing slash, and refuses credentials, a path, a query, a fragment, port zero
and a host that `http::Uri` rejects (`OriginError::Unparseable`).
`Origin::loopback` accepts plain HTTP only to a literal loopback socket address
with a nonzero port, for local fixtures and tests.

`client.request(method, segments)` starts a `RequestDraft` below the origin.
Each segment is percent-encoded, so `/`, `?`, `#` and `%` stay inside it: pass
`["v1", "effects"]`, not `["v1/effects"]`, which is sent as one encoded segment.
For an endpoint whose path ends in `/`, use
`client.request(Method::POST, ["v1", "effects"]).trailing_slash()` before
`prepare()`. It sends `/v1/effects/`; repeated calls add no further slash, and
the origin root remains `/`. Empty or dot segments are still refused.
`header` marks every value it is given sensitive and refuses `Host`,
`Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade`, `TE`, `Trailer`,
`Expect`, `Keep-Alive`, `Proxy-Connection`, `Proxy-Authorization` and
`Content-Type`; the content type travels with `body` or `json`. `prepare()`
supplies `Accept: */*` only when the caller supplied no `Accept`; explicit values
keep their order and sensitivity. It
reports the first problem as a value-free `PrepareError` before an exchange
exists: an empty segment, or one whose part before a `;` is empty
(`EmptySegment`); a `.` or `..` segment, which URL normalization would drop
silently, or one whose part before a `;` is `.` or `..`, which servers that strip
`;` path parameters would read the same way (`DotSegment`); a segment containing
a tab, line feed or carriage return, which the URL parser deletes before it
applies its dot-segment rules, so that `.\t.` would become `..`
(`ControlCharacter`; other control characters are percent-encoded inside the
segment); a URL that is not a valid `http::Uri`, for example one longer than the
`http` crate accepts (`InvalidUri`); a reserved header; a second body; a JSON
serialization failure; the `CONNECT` method; or a builder failure (`Build`).
`Build` also covers a check that every segment survives URL normalization as
exactly one segment, which is defence in depth: no known input reaches it after
the refusals above. Nothing connects before `send`. `PreparedRequest` is not
`Clone`, and `send` consumes it, both checked by `compile_fail` doctests, so a
second attempt is a new preparation in the application's own code.

## What stays with the application

Call the exchange from the crate that owns the provider protocol. That crate
decides what a status and body mean, whether and when a request may be replayed,
idempotency keys, Retry-After, dispatch fences and their release, reconciliation
of `Unknown`, token acquisition, request signing, webhook ingress, which
destination an operator may configure, and what to record. Only an outcome for
which `proves_unsent()` holds can justify releasing a fence or refunding a
reservation without reconciliation. `Unknown` and a dropped send future keep the
reconciliation path, and reconciliation must tolerate a request that reaches the
provider after the exchange has returned. `Responded` needs provider-specific
interpretation before it means accepted, refused or retryable.

## Deadlines

The exchange deadline is the caller's deadline minus `RESERVE` (50 ms).
Connection setup begins only with at least `MINIMUM_ATTEMPT` (50 ms) left before
that exchange deadline. DNS, TCP, TLS and HTTP/1 setup have one connect timeout
of more than zero and at most 60 seconds, inside the same exchange deadline.

Before handoff, cancellation wins over the exchange timer, which wins over
connection progress. The final clock/cancellation check sits immediately before
`send_request`, with no await between them. An expired or cancelled exchange
that has not handed its request to the connection returns `NotStarted`, even
when TCP or TLS setup already began. A setup error or connect timeout returns
`NotDispatched`. These outcomes follow owned phases; they do not infer dispatch
from reqwest or hyper-util error kinds.

After handoff, an available response or body frame wins over cancellation and
the timer, and cancellation wins over the timer. Each write, vectored write,
flush and shutdown checks the gate before polling the underlying transport.
The TCP stream under TLS is guarded too, because a TLS read can write pending
records. After stopping, the connection can still read an available reply but
cannot advance its writer. A queued or partially written request therefore
cannot resume writing when a stalled exchange is polled after its deadline or
cancellation. No detached connection task can progress while the exchange is
unpolled. Without a response head, interruption after handoff is `Unknown`;
a received status survives every body failure.

With `operation`, await `send_in(context, limit)` directly in the work phase of
`reserve_finalization`, then record the outcome in the finalization phase.
`RESERVE` lets classification precede an outer deadline; it is not a recording
budget. Dropping a send future drops its connection and produces no outcome:
treat a lost exchange as `Unknown`. An outer `run`, `retry`, `timeout` or
`select!` can still discard a ready exchange according to its own precedence.
Sending requires a Tokio runtime with its time driver enabled.

## Asking a decision before handoff

An application that must check something last before an irreversible request,
such as whether the actor is still authorized or a key lease is still live,
passes the check to `send_decided(deadline, limit, decide)`, or
`send_decided_in(context, limit, decide)` with `operation`. Run before `send`,
the same check would be followed by connection setup of up to the connect
timeout. `decide` is an `AsyncFnOnce` that returns `Verdict::Allow(a)` or
`Verdict::Refuse(r)`; the exchange owns where it runs:

1. Entry checks and connection setup are those of `send`, except that the
   setup wait also reads cancellation and both deadlines directly before every
   poll, so a task that leaves it no cooperative budget still sees them.
   `decide` is invoked only after setup succeeds. The plain form passes it the exchange deadline,
   the caller's deadline minus `RESERVE`. The `operation` form passes a child
   context with that deadline under the caller's cancellation. The exchange
   owns that child scope and cancels it right after the handoff, or as it
   returns without one or is dropped, always before it destroys the decision
   future: state that future still holds when it is destroyed sees the scope
   ended, while cleanup the decision runs inside its own final poll, such as
   locals an async block drops as it returns, runs with the scope live.
2. The decision future is polled inside the exchange future, never spawned.
   Each poll drives the idle connection first, then the decision. A peer
   close, bytes sent before any request or a connection failure that the
   runtime had recorded when the poll began is therefore read, and recorded,
   before a verdict in that poll. Tokio's read skips readiness when the
   task's cooperative budget is spent, so while the connection runs and no
   stop is ready, the decision is asked only past Tokio's yield point, which
   then yields. Once cancellation or the deadline is ready, or the connection
   has ended, no handoff can follow, so the decision is asked as usual. A completed
   decision is always reported, even when a stop is ready in the same poll. A decision still pending at
   cancellation or the exchange deadline is dropped; while it is pending,
   the cancellation future and the timer are polled so that they hold the
   exchange's waker, and then cancellation and the clock are read directly, so
   a decision that spends the budget cannot hide an elapsed timer and a stop
   that arrives while they are polled still ends that poll. With the
   `operation` form, the child's deadline is the exchange deadline, so a
   decision waiting on its own deadline can end either as its verdict or as
   `Undecided`; neither sends.
3. After `Allow`, only synchronous checks precede `send_request`: the clock and
   cancellation gate, then whether the connection was seen to end. No await
   and no application code separate the verdict from the handoff: the exchange
   keeps the decision's scope and the completed decision future until right
   after the request is queued, or until it returns without one.
4. After handoff the exchange behaves exactly as `send`.

| Outcome | Reasons and `label()` | What this attempt established |
| --- | --- | --- |
| `NotAsked` | `NotStarted`: `not_asked.deadline`, `not_asked.cancelled`; `NotDispatched`: `not_asked.connect_timeout`, `not_asked.connect_failed` | The decision was never invoked and nothing was handed off. |
| `Undecided` | `reason()`: `DeadlineTooClose` (`undecided.deadline`), `Cancelled` (`undecided.cancelled`) | The decision was pending when the exchange stopped and was dropped. Nothing was handed off. |
| `Refused(r, _)` | `refused` | The decision refused with `r`. Nothing was handed off. |
| `AllowedUnsent(a, _)` | `reason()`: `DeadlineTooClose` (`allowed_unsent.deadline`), `Cancelled` (`allowed_unsent.cancelled`), `ConnectionEnded` (`allowed_unsent.connection_ended`) | The decision allowed, but the exchange had stopped or the connection had ended. Nothing was handed off. |
| `Handed(a, _)` | `Unknown`: `handed.unknown.deadline`, `handed.unknown.cancelled`, `handed.unknown.transport`; `Responded`: `handed.responded`, `handed.responded.body_too_large`, `handed.responded.body_deadline`, `handed.responded.body_cancelled`, `handed.responded.body_transport` | Handed off, with the same evidence as `Exchange::Unknown` and `Exchange::Responded`. |

`DecidedExchange` is exhaustive and `#[must_use]`, and `proves_unsent()` holds
for every outcome except `Handed`. That proof rests on the owned fact that
`send_request` was never called, not on any hyper error. Every outcome for
which it holds carries evidence that is opaque, not `Clone` and produced only
by this package: `NotAsked` holds `NotStarted` or `NotDispatched`, and
`Undecided`, `Refused` and `AllowedUnsent` are their own evidence types. A
wrapper therefore cannot create unsent evidence, even from a refusal value of
its own; `compile_fail` doctests reject hand-built evidence, the bare refusal
value and a variant holding another state's evidence. The evidence is not tied
to the exchange that produced it or to the value beside it: code that holds a
genuine outcome can move its evidence, once, into another outcome value, as
with `NotStarted` and `NotDispatched` in `Exchange`. Report each exchange's own
outcome. `Debug` never formats `a`, `r`, URLs, headers or bodies.

The exchange sees what the runtime had recorded as ready when the verdict's
poll began: Tokio reads a socket only after its I/O driver reported it ready,
and the exchange hands an allowed request off only after a read that stopped
for lack of input, not for lack of cooperative budget. Over TLS a
`close_notify` ends the connection although the socket stays open, while a
post-handshake record without plaintext, such as a session ticket, does not.
The yield point past which the decision is asked also yields in a poll traced
by Tokio's unstable task dump, where reads return pending without looking;
that follows from the pinned Tokio source and has not been run. On a
multi-thread runtime, readiness recorded while the verdict's poll runs is seen
only if it comes before that poll's read. A peer close or early bytes recorded
later are not seen. The allowed request is then handed off, and what follows
is ordinary post-handoff evidence: `Unknown`, or `Responded` when bytes the
peer sent early are read as the response. A missed end never produces an
unsent outcome.

The gate owns only where the decision runs. What it checks, anything it
changed before an `Undecided`, dispatch fences and reconciliation stay with the
application. The decision has no budget of its own: setup, the decision and
the response share the exchange deadline. Plain `send` and `send_in` remain
for exchanges that carry no decision.

## Response-body storage

A response body can hold credentials or personal data, so this package overwrites
the heap storage it allocates for a body with zeros before releasing that storage:

- when the read stops early, with `Body::TooLarge` or any `Body::Failed`;
- when the exchange future is dropped while reading the body;
- when the buffer grows, for the allocation being replaced; and
- for `Body::Complete`, when the last `Bytes` handle is released. Clones and
  slices, on any thread, share one owner and stay intact until then.

The guarantee stops at that storage. It does not reach hyper's read buffer, rustls
or kernel buffers, response headers or request bodies. A copy is the caller's to
wipe, including `Bytes::to_vec`, `Vec::from(bytes)`, `BytesMut::from(bytes)` and
parsed values. A returned body is never uniquely owned, so `Bytes::try_into_mut`
returns `Err`, and `Vec::from` and `BytesMut::from` always copy instead of
reclaiming the allocation.

The wipe runs in a destructor, so a leaked or forgotten handle, an abort and
process exit skip it. Live bytes are not locked in memory, so swap, hibernation or
a core dump can capture them. Wiping takes time proportional to the allocation and
runs without yielding on the thread that releases it: about 18 ms for 64 MiB in
one release-build measurement.

## Limits

- `ResponseLimit` accepts 1 byte to 64 MiB. A declared or streamed length above
  it returns `TooLarge`; chunked framing is removed and content codings remain
  encoded. Preallocation is capped at 1 MiB and buffer growth stays within the
  limit. Growth copies into a new allocation before releasing the old one, so two
  allocations briefly coexist, together below twice the limit. A completed body
  keeps the allocation it grew into, at most twice its length and never above the
  limit, until its last handle is released. A body delimited only by connection
  close cannot reveal truncation.
- Deadlines are cooperative. Scheduling delay, synchronous certificate
  verification on macOS or growing a large body's buffer can delay return beyond
  `RESERVE`. One growth step copies and wipes the old allocation without
  yielding. Separate release-build measurements of copying and wiping 64 MiB
  give an estimated combined cost of about 56 ms (38 ms + 18 ms). A gate cannot
  interrupt an already-entered poll or eliminate thread preemption between a
  clock check and a socket operation. The handoff and write checks have no
  intervening await. Bytes already accepted by the kernel can arrive later,
  including through TCP retransmission. `Unknown` remains necessary.
- A request that fails after handoff remains conservatively `Unknown`, even if
  no byte was actually written. Only owned pre-handoff phases prove unsent.
- No formatted value from this package includes URLs, queries, header values or
  bodies. Response accessors retain the actual headers and body; header values
  are sensitive. A query still reaches the provider and intermediaries.
- A decision poll that blocks delays the exchange like any other poll; the
  exchange can drop a pending decision but cannot stop work it spawned or a
  remote effect it started. An allow verdict returned after the deadline is
  `AllowedUnsent`; a late refusal is `Refused`.
- While the decision has been invoked, the connection runs and no stop is
  ready, other work in the task that leaves it no cooperative budget defers
  the decision; a task that never yields budget to it gets, at the first stop,
  the decision's verdict if it is ready then and `Undecided` otherwise. A
  setup still pending at a stop is `NotAsked` without invoking the decision,
  and once the connection has been seen to end, a ready allow verdict is
  `AllowedUnsent(ConnectionEnded)` before any stop.
- Without cooperative budget, `send`, `send_in` and every exchange after its
  handoff observe their stops only in polls that have budget, because their
  waits are `tokio::select!` and Tokio timers; a task that never leaves the
  exchange budget delays those outcomes. The decided path reads its stops
  directly before the handoff, during setup and while it decides.
- The package adds no instrumentation. `Exchange::label()` provides twelve
  fixed labels and `DecidedExchange::label()` eighteen.
  rustls-platform-verifier can log certificate failures and names; rustls can
  log names and certificates when another dependency enables `logging`.
  Application logger configuration owns filtering. The outbound transport no
  longer invokes reqwest or hyper-util's legacy client, so their destination
  and pool logs are absent from this path.
- Provider semantics, replay authorization, idempotency keys, Retry-After,
  dispatch fences and reconciliation remain application-owned. HTTP/2, proxies,
  signing, token acquisition, certificate pinning and operator-supplied
  destinations remain unsupported.

## Features

`operation` is off by default. Without it, the package has no Batter dependency,
so a provider crate that cannot depend on `batter-core` can still use the
exchange. With it, `PreparedRequest::send_in(&OperationContext, ResponseLimit)`
takes the context's deadline and cancellation: a context already cancelled
returns `NotStarted` with reason `Cancelled` before the deadline is checked,
matching `batter-core`'s precedence. Cancellation during connection setup also
returns `NotStarted(Cancelled)`; cancellation after handoff returns
`Unknown(Cancelled)` or `Body::Failed(Cancelled)`. Pass the work phase of a
context whose finalization is reserved, and record the outcome in the
finalization phase. A cancelled context, including one whose parent was
cancelled, runs no recording step, so the dispatch fence that the application
wrote before sending is what remains held. With it,
`send_decided_in(&OperationContext, ResponseLimit, decide)` asks a decision
under the same context; see [above](#asking-a-decision-before-handoff). The
facade's `outbound-http` feature enables `operation`.

## Platform and verification

This crate follows the workspace's Unix-only platform policy; Windows is
unsupported and not planned. Earlier macOS results in `batter-8e8r` predate the
owned-connection transport. Its executed checks belong to `batter-u387`, and
the package's whole suite has since run locally on macOS arm64 for
`batter-0naj.1` (from 2026-11-30); no hosted macOS run is claimed. The current lockfile resolves
hyper 1.11.1, hyper-util 0.1.20, tokio-rustls 0.26.6, rustls 0.23.46,
rustls-platform-verifier 0.7.1, Tokio 1.54.1, bytes 1.12.1 and zeroize 1.9.1.
reqwest 0.13.5 is dev-only.
The package's own tests compile its gzip/HTTP2 features as unification controls;
the facade example executes the owned transport without that control client.
Tests also exercise real TLS 1.2/1.3 with untrusted certificate rejection and a
private explicitly trusting verifier, including a readable response at expiry,
and a decided exchange whose peer sends a session ticket (handed off and
answered) or a `close_notify` with TCP left open (`AllowedUnsent`, no request
byte) while the decision waits.
Response-body wiping is observed by private unit tests recorded in `batter-53nf`;
when that work was recorded (2026-11-09) they had not been executed on macOS.
They are unconditional package tests, so the local macOS arm64 runs of the
package suite for `batter-0naj.1` executed them, with the decision gate's
checks, including private tests over the production gate and driver. Those
runs are recorded in `batter-0naj.1`; no Linux or hosted run of them is claimed.
See `docs/references.md` at the workspace root for the inspected sources and
`docs/guarantees.md` for the contract and evidence.

Run `cargo test -p batter-outbound-http --all-features --locked`, and
`cargo test -p batter-outbound-http --no-default-features --locked` for the build
without `batter-core`, then the workspace verification script. The tests run
against a scripted loopback peer that records every connection and raw request.
Tests that build an HTTPS client need a non-empty host certificate store, which
on Linux follows `SSL_CERT_FILE` and `SSL_CERT_DIR`; loopback clients never read
it.

## Capacity evidence

Run `python3 scripts/measure_outbound_http.py` from the workspace for release-build
connection-churn, resolver-queue and production-buffer measurements. See the
[executed assessment](../../docs/evidence/outbound-capacity-2026-11-11.md) for
observed scheduler costs and remaining production-promotion evidence. Loopback
measurements do not establish cloud NAT capacity or TLS throughput.
