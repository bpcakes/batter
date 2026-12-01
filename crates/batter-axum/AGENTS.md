# Axum adapter guide

## Purpose

Translate the foundation's operational contracts into Axum request and probe
behavior. Own validated browser credential transport mechanics while keeping
credential meaning, authentication, authorization, CORS, business logic, and
wire-envelope policy at the composition root.

Follow the root [Unix-only platform policy](../../AGENTS.md#platform-scope).
Windows support and non-Unix fallbacks are out of scope.

## Key entrypoints

- `src/lib.rs` contains the supported policy and value types: `RequestPolicy`,
  `ResponseConstructionBudget`, `HttpObservationLevel`, `HttpFailure` and
  `RequestInterruptionResponder`. It defines no request middleware.
  The responder attaches private interruption evidence to its returned response;
  admission consumes it into one core `ResolvedOutcome<Response>` before telemetry.
  Direct boundary interruptions render without handing evidence to another
  admission. Both paths return the exact response without a separate storage slot
  or a second renderer invocation. Private `FailureRendering` owns request-policy
  failure rendering, including early rejection. `src/rendering.rs` owns the opaque
  `PolicyResponse` output of every stored failure, browser, probe and fallback
  renderer. Its construction removes recycled interruption evidence before the
  responder alone can attach a current reason; keep raw responses out of those
  private callback signatures.
- `src/low_level.rs` is the public `low_level` namespace: the physically
  relocated `observe_http`, `request_admission`, the combined `request_scope`
  compatibility entry point and the status-only `readiness`/`liveness` probe
  handlers, plus re-exports of `operational_http`,
  `operational_http_with_quota`, `dependency_readiness` and the three
  `register_http*` helpers. These eleven items have no crate-root alias; keep
  them reachable only here. `src/low_level/router_client.rs` owns
  `RouterClient`, the in-process transport over a caller-composed router: the
  one-time router preparation, the arrival-shaped entry check and the
  dispatched-response marker removal. It has no crate-root alias either, and
  cannot become an `InProcessClient`. `read_unchecked_cookie` is the deliberately
  unchecked cookie reader that replaced `browser::read_cookie`; keep it here,
  under a name distinct from the removed one, with no `browser` alias, and keep the supported types, `AdmittedRequest`,
  `CorrelationId`, `render_infrastructure_failure`, `readiness_status`,
  `default_readiness_level`, the `browser` primitives and `quota_observation`
  at the root, where the canonical path uses them.
- `src/admitted.rs` owns the private admission record, the `AdmittedRequest`
  extractor that guarded handlers use instead of raw extensions and its
  sanitized `AdmittedRequestRejection`.
- `src/streaming.rs` owns `AdmittedRequest::into_streaming_response`,
  `BodyScope` and the private `OwnedBody` that wraps the built
  response's body; `src/streaming/budget.rs` owns the validated `BodyBudget`,
  `src/streaming/scope.rs` the `BodyScope` a stream receives,
  `src/streaming/poll.rs` one poll of the source, and
  `src/streaming/end.rs` the outcome labels, the wait of a pending body
  (its timer and cancellation wait, which hold the polling task's waker)
  and the unwind-safe ending guard.
  `src/streaming/yielded.rs` passes uniquely mutable data through and copies
  other data and trailer values into transport-owned storage. Release the
  original handles under the hand-over dispatcher. Map a source error to the
  adapter's fixed failure after protected destruction. Check the original
  frame wait and body context between trailer values and before acceptance.
  `src/streaming/start.rs` owns the private per-request
  `BodyStart` (the `OperationContinuation` and the request method) and the
  rule for the length a built response declares.
  The admission record carries that `BodyStart` and the shared observation
  state the body starts from; `src/observation.rs` publishes the request's span
  context there once.
- `src/boundary.rs` owns the canonical `HttpBoundary`/`AssembledHttp`
  composition, sealed so assembly is consumed only into protected registration
  or `in_process()`, and `src/boundary/client.rs` owns the resulting opaque
  `InProcessClient`, which delegates preparation and every request to the
  `RouterClient` in its private field, the `InProcessRefusal` response marker
  that `RouterClient`'s entry check attaches to a refusal, and the compile-fail
  controls that reject recovering, mutating or serving the client or forging
  the marker.
  `src/boundary/guarded.rs` owns the `GuardedRouter` builder. Probe
  routes remain outside admission while the guarded router's default, custom,
  nested, and method fallbacks remain inside it. `src/boundary/fallback.rs`
  provides the alternative metadata-only unmatched-path renderer outside
  admission; assembly rejects combining it with guarded root/nested fallbacks. `src/boundary/assembly.rs`
  owns validation order and group composition; `src/boundary/declared.rs` owns
  `RouteInventory`, the inspection copy of a router admitted through
  `GuardedRouter::from_router` and request dispatch to its declared routes.
  `src/boundary/group.rs` owns `RouteGroup`, `GroupPolicy`, `BrowserPolicy` and
  the per-group layer order; `src/boundary/pattern.rs` decides whether two
  retained route patterns share a request path under the pinned matchit 0.8.4
  rules, `src/boundary/pattern/index.rs` indexes admitted routers' declared
  patterns under the same rules so dispatch offers a request only to routers
  with a matching declared pattern, and `src/boundary/inventory.rs` confirms
  probe and group collisions through inert routers. `src/boundary/probe.rs`
  owns `ProbePath` and the handlers of application-rendered probes; the
  boundary's optional probe response policy is layered around the probe routers
  in `src/boundary/assembly.rs`, before anything is merged into them.
- `src/browser.rs` and `src/browser/` own trusted browser-origin validation,
  duplicate-aware named-cookie transport, exact mutation-signal checks, and
  private-response headers with a typed same-origin/no-referrer choice.
  `src/browser/credentials.rs` owns the private credential record and the
  `BrowserCredentials` extractor that reads only it; the gate that records it
  per group lives with `BrowserPolicy` in `src/boundary/group.rs`. They do
  not own account/session state, CSRF token protocols, route selection, CORS,
  or application error rendering.
- `src/observation.rs` privately owns response observation and tracing lifetime;
  its single internal composition entry has no admission policy. Its shared
  private state lets nested adapter middleware contribute retained facts to
  the one outer completion event.
- `src/correlation.rs` owns opt-in `operational_http` (published through
  `low_level`), generated `CorrelationId`
  and the standard infrastructure renderer; it composes the existing observer once.
  Its private operational marker carries the generated identity that admission
  records. Its private `renderer_parts` filter removes every record in the
  `private_records!` type list at every application renderer boundary,
  retaining public metadata. Its `carries_private_record` predicate, for the
  in-process entry check, is generated from the same list, so the two cannot
  diverge.
- `src/quota_observation.rs` owns bounded facts and a single-take writer for
  `low_level::operational_http_with_quota`; its consuming start/finish states prevent terminal
  facts from being downgraded. Native quota execution belongs in batter-runlimit.
- `src/readiness.rs` translates the foundation's valid readiness decision into
  HTTP status, response extensions and observation severity, and applies them
  after an application probe renderer returns.
- `src/serving.rs` registers any bound `axum::serve::Listener` plus a router with
  the supervisor, including the listener's opt-in direct peer `ConnectInfo`
  through protected authority. Transport policy stays with the listener.
  `src/serving/forced_close.rs` owns the private gate that wraps the listener
  and fails every accepted connection's I/O halfway between forced
  cancellation and the supervisor's abort deadline, and `ForcedCloseIo`, the
  connection I/O type Hyper holds, published only as
  `low_level::ForcedCloseIo` so an application can name it when it recovers
  an upgraded connection by downcast.
  `src/serving/completion.rs` owns the private make-service wrapper whose
  per-connection service, response futures and response bodies hold
  `TaskTracker` tokens, so the registered server returns only after each was
  destroyed.
- `../batter/examples/http_service.rs` demonstrates adoption of these public helpers.
  `http_service/config.rs` owns its explicit file/environment settings and
  configured router capacity; example tests run in normal Cargo discovery.
- `tests/http.rs`, `tests/telemetry.rs`, `tests/observation.rs` and
  `tests/scoped_dispatch.rs` cover failures, complete-router observations,
  middleware placement, and future destruction. `tests/operational/` covers forged/concurrent IDs,
  all readiness reasons and native startup/drain; `tests/operational/forced_close.rs`
  covers connections closed within the cancel allowance with cleanup run, and
  a body surviving wrapper abort when that allowance is zero, through both
  `register_http` and the direct-peer registration;
  `tests/operational/forced_close/slow_destructor.rs` covers a pending body or
  in-flight handler still being destroyed after Axum counted its connection
  finished; `tests/operational/forced_close/upgraded.rs` covers recovering an
  upgraded connection's socket through `low_level::ForcedCloseIo`, by both
  registrations, and, over an in-memory listener, the bytes Hyper read with
  the upgrade request returned in the downcast's buffer; assert a division of
  bytes between that buffer and the I/O only there, never on a socket;
  `tests/operational/rendered_probes.rs` covers application-rendered probes
  outside admission, every decision through a contradicting renderer and
  application conditions. `tests/operational/admitted_request.rs` covers the
  extractor behind every group, its rejection outside admission and in both
  unsupported lower-level orders, and forged or replaced raw extensions.
- `tests/tls_serving.rs` and `tests/tls_serving/` serve the canonical assembled
  boundary over a test-owned rustls listener with a generated certificate. They
  own the certificate, provider, accept loop and handshake, because those are
  application policy; keep them out of `src/`. They cover acknowledgement before
  readiness, the transport peer, drain with a connection still streaming,
  destruction of an accept parked in its handshake, and release of rejected and
  abandoned listeners.
- `tests/browser.rs` and `tests/browser/` cover the public browser transport
  matrices, sanitized failures, Set-Cookie append/removal, mutation precedence,
  and real Axum private-response layer placement, both referrer choices,
  overwrite and non-weakening nesting.
- `tests/route_groups.rs` and `tests/route_groups/` cover the consumer-shaped
  default/upload/private-browser composition, per-group deadlines, browser
  rejections and headers, rejected overlaps, probes inside groups, invalid
  groups, and one correlated observation, scoped dispatch and context
  cancellation across groups. The pattern unit tests compare the overlap
  analysis with native Axum routing over every short path a witness can use.
  `tests/route_groups/admitted.rs`, `admitted_dispatch.rs` and
  `admitted_validation.rs` cover admitted routers: declared routes inside their
  group's policy, dispatch among several admitted routers, unreachable
  undeclared routes and fallbacks, layers reused across served requests, and
  probe, inventory and overlap rejections without polling application code.
  `tests/route_groups/credentials.rs` covers every row of the credential
  decision, method rewriting by an application layer, an admitted router and
  lower-level compositions. `tests/route_groups/reused_routing.rs` covers the
  client's refusal of whole extension maps captured from routed, nested,
  invalid UTF-8, fallback and native `nest_service` dispatches and of each
  routing record alone, before any layer or handler runs, with one static
  ERROR event and no completion. Its refused maps, apart from the logging
  test's, are captured from a bare `Router`, so no private record masks the
  routing check;
  `reused_routing_accepted.rs` covers
  arrival-shaped requests with application extensions, a copied or forwarded
  refusal marker removed from a dispatched response, the copy-by-type
  migration, nested captures accumulating inside one dispatch and an outer
  `DefaultBodyLimit` reaching the router of a request forwarded whole.
  `reused_request_state.rs` covers the refusal of a map that keeps only the
  boundary's own records, of maps captured behind each of the four
  record-writing `low_level` wrappers around a service that is not a
  `Router`, of a live request an outer router or one of those wrappers
  forwards whole, the rebuilt request they must send instead (method,
  version, target, headers, body and a copied extension, also under `nest`
  and `nest_service`), the accepted public values a `request_admission`-only
  map carries, replaced by a live context for an admitted route, the
  inherited context that rendered probes, the fallback renderer, admission's
  failure renderer and a
  router without admission receive (`batter-nff2.1`), and a copied public
  `CorrelationId` that is not refused; `src/correlation/tests.rs` requires one
  fixture per listed private record, holding only that record, refuses each
  alone, and checks that the renderer filter keeps public values.
  The pattern unit tests also compare the parser with Axum's own route
  registration, and the declared-pattern index with native routing.
- `benches/declared_dispatch.rs` measures in-process request cost through
  1, 16 and 64 admitted routers for the native route, first and last admitted
  matches and a miss. Under `cargo test` it only sends each request once.
- `tests/http_lifetime.rs` and `tests/http_lifetime/` own real HTTP/1.1 socket,
  handler/body, direct-server and cleanup comparisons. They reuse only private
  workspace `test-support/process/` mechanics, never another package's fixtures
  or self-tests; keep report inspection and later body release separate.
- `tests/http_lifetime_observations.rs` and `tests/http_lifetime_observations/` own real HTTP/1.1
  connection/upload/stream/disconnect milestones through shutdown. Both targets
  use `tests/support/http_process.rs` for PID-bound launch and scenario completion,
  plus the shared Unix watchdog, including under focused Cargo discovery. The
  observation `driver.rs` owns startup/exercise/teardown; both targets use shared
  complete-phase budgets. Keep report and running ownership outside reconciliation
  and timeout the exercise future inside its joined task. Terminal report waits
  and dependent assertions belong to teardown; only the blocked-body abort case
  exposes a deliberate intermediate observer checkpoint. Retain event/wire wait
  diagnostics on cancellation without competing private timers; retain capture
  in the driver and recheck handler-entry counts after terminal shutdown.
- `tests/support/http_graceful.rs` observes the resolved native connection event
  for both lifetime targets. Keep its current-thread requirement and fail on
  missing native evidence; the signal producer is not connection acknowledgement.

## Edit here for X

Change HTTP policy and rendering here. Change operation/lifecycle semantics in
`crates/batter-core`. Keep `RequestPolicy`'s combined readiness and deadline contract unless
a separately approved API change calls for decoupling. Update the root HTTP
contract, source map and implemented status, then record executed checks in the owning Bead.
Keep raw durations outside `RequestPolicy::new`; validation belongs to the opaque
adapter-owned `ResponseConstructionBudget` witness.

## Invariants

The adapter depends on the foundation, never the reverse. Use
`batter_core::telemetry::with_current_dispatch` inside the async request entrypoint to
retain first-poll capture and protect full future destruction. Keep observation
guards and nested spans inside the wrapped future. Do not duplicate its private
pin/drop implementation. Nested Batter observers intentionally emit once; keep
adapter facts in the library-owned shared observation state so wrapper order
cannot discard them. Bound response construction without claiming body
streaming or detached connection-task shutdown. Keep probe routes separate from
guarded business routes. Serving accepts any `axum::serve::Listener`; never move
certificate, provider, protocol-version, ALPN or handshake policy into the
adapter, and never claim that a listener's own spawned work was joined.
Keep the forced-close gate inside the registered component future, never in a
spawned task, and close it only after cancelled handlers have had part of the
cancel allowance to write their interruption responses. Fail reads and writes
alike once it is closed. Record the polling task's waker on every I/O poll,
before reading the closed flag, not only on a pending one: Hyper can wait on a
body alone after ready polls, with pipelined bytes buffered or its read side
closed. Keep that to one `AtomicWaker` registration per poll, with no lock,
measure the halves from `ShutdownSignal::forced_cancellation_at`, not from
when this task observed cancellation, recompute the close instant when
`ShutdownSignal::abort_deadline_before`
reports an earlier abort, and wake outside the registry lock. Keep that
computation behind the private `StopClock` trait, implemented by
`ShutdownSignal`, so its paused-clock unit test drives the same code. Never close
when no interval is left, whether at cancellation, as with a zero cancel
allowance, or after the deadline moved to an instant already passed, nor when
no abort deadline is known: that only races the wrapper abort and fails
interruption responses.
Do not describe upgraded connections, handler-detached tasks, a connection
task that never yields or a zero cancel allowance as covered; the
wrapper-abort contract still applies to them. The gate changes the concrete
I/O type inside every HTTP/1 upgrade to `TokioIo<ForcedCloseIo<L::Io>>`, on
both registrations: keep `ForcedCloseIo` nameable under `low_level` only,
with `get_ref` and the consuming `into_inner` as its whole surface and no
mutable access to the inner I/O, state on both that I/O done on the
listener's own type bypasses the close (a shared `TcpStream` reference reads
and writes), describe that bypass per operation, since only `into_inner`
removes the registry entry and a task that last polled through the wrapper
is still woken, even by a close already under way at recovery, call the
downcast recovery HTTP/1 only, keep the buffered bytes of an upgrade beside the socket in every
recovery example, keep its registry entry in a field of its
own so recovery removes it, and treat any further wrapper around the
listener's I/O as a public compatibility change that needs its own recovery
path and `Breaking:` entry. Never treat Axum's graceful
return as proof that connections were destroyed: it counts one finished before
its task destroys the connection future, which still holds the in-flight
handler future and the response body after an I/O error. Keep the completion
token in every connection's service, response future and response body,
declared after what it guards, and await every token's release after Axum
returns, inside the registered future; a destructor still running at the abort
deadline must leave the wrapper to be aborted.
An owned body starts its context from the admission record's continuation,
never from a second `admit_root`. Keep that continuation in the record's
take-once slot shared by every clone, and honour it only while the request's
own context is live; a refused start gets an already-cancelled standalone
owner, never a root under process cancellation. Cancel the body's context on
every ending, including destruction and a panicking builder. Report an application panic (a builder
that never returned, a poll that unwound, an end or size query that unwound,
the destruction of a swallowed empty frame that unwound, destruction while
unwinding) as `panicked`, never as a departed peer; mark every call into
application code outside a poll, other than destruction's own caught query,
through the one `call` helper. Ask the
source for its end during destruction only under the captured dispatcher and
inside `catch_unwind`, finishing before the panic continues, and never ask it
again after a transport's query unwound. End the body when it yields trailers, its last frame, with the outcome a
source's end would get: Hyper destroys the body then, but another holder polls
on and must find the end without the source being asked again. Judge the outcome only
by what the body itself can know: the length the response the builder returned
declares, read once at the hand-over through `BodyStart::declared`, and what
the source then does. That length is the response's `Content-Length`, counted
only as plain digits with every value equal, else the body's exact size, and
none for a response that carries no content by HTTP's own rules (answering
HEAD, a 2xx answer to CONNECT, any 1xx, 204 or 304). A source that reaches its
end, or a body destroyed once it yielded its declared length, is `completed`;
a source that reaches its end short of that length is `failed`; a body
destroyed before either is `dropped`, or carries the reason its scope was
already cancelled or expired for. Never make the outcome depend on how a
transport frames or writes the message, on a header or size that appears after
the hand-over, or on which message carries the body: do not mirror Hyper's
encoder or its refusal rules, do not settle the length again from a later
response, and do not reintroduce a thread-local, task-local or
request-carried association between a body and a message. Five review rounds
found a new defect in that machinery each time (`batter-9wig.11`); a body
cannot observe what it guessed at. Keep the rule identical in-process and
on the registered server, but never claim the outcome is: it also depends on
whether the holder stops polling, as Hyper does once a length is written, or
polls on, as a collecting test does, so an in-process result is evidence for
the rule only. Never describe the outcome as what the peer received, or as
detecting a head the transport refused: `completed` beside a message the
transport aborted or never wrote, and `dropped` beside one it delivered
whole, are all possible and documented. State the rule once, complete, and
give an outcome example only as an exercised case that names every input it
depends on: the length the built response declared, the bytes already
yielded and to whom, whether the source reports its end, when the holder
destroys the body, and the protocol (only HTTP/1 is exercised). Three review
rounds each found a general example that omitted one. The registered
server's response body only holds its completion token and forwards every
call unchanged. Own the built body before asking it anything, so a query that
unwinds at the hand-over still ends it before it is destroyed. Ask the
built body for its size at the hand-over only where the status and headers
leave the declaration to it, and drop the admission record, which can hold
the last copy of application-supplied request extensions, before the
response is assembled. The unwind contract covers the application's code
for the body and nothing else: the builder, the source's polls and
questions, and the destructors of the source and of what it yielded. Treat
a poll or question that unwinds as the body's end at every entry point:
remember it, cancel the scope with that unwind caught (not from a guard's
destructor inside it; a body destroyed while its holder unwinds still
cancels from its own destructor), return an error at the next poll, answer
questions without the source, and never enter the source again. In the ending, one guard
(`streaming/end.rs`) owns the source, any rejected answer, whatever the
source yielded that the poll has yet to return (trailers, a stream error)
and the wait: emit the event with the request span entered, not only
parented, because span-scoped filters need it current; destroy the source
inside the span and under the hand-over dispatcher, apart from a rejected
answer and from the kept value, each with an unwind from another caught (so
a second destructor that panics replaces the first panic instead of
aborting, the superseded payload being destroyed under the same
dispatcher); if any unwound, destroy the kept value too, let the unwind
continue, release the wait, and keep
the body off a clean end until one more poll has returned an error, without
a second event, after which it reports its end and a size of zero. Never
decide by `thread::panicking()`: a body destroyed during an unrelated unwind
keeps its span. An ended body holds no dispatcher, span or timer. Create,
arm, poll and destroy the body's wait under the hand-over dispatcher only,
on every path: Tokio's timer carries tracing state of its own when built
with `tokio_unstable` and `tracing`, and releasing it under another
subscriber panics in `tracing-subscriber`.
The boundary: the tracing subscriber and task wakers are infrastructure
assumed not to unwind. `tracing-subscriber` does not restore its registry
after a layer callback panics, Tokio stops notifying the remaining waiters
after a waker panics (tokio-util 0.7.20, the workspace minimum, no longer
poisons a parent cancellation token then, but still leaves the later
waiters unwoken), and an event the body emits from its destructor during such an
unwind aborts the process. Make no claim, add no machinery and write no
test for a panicking subscriber or waker: fifteen review rounds showed that
each defence widened the claim and failed at the next edge (ADR-008, third
to fifth assessments).
State a bound as ending the body at a poll, never as what the peer sees. Do not
claim truncation is visible to an HTTP/1.0 peer for a body without a declared
length: Hyper delimits it by closing the connection. The observer publishes the request span
in its shared state only while it is alive and clears it when it finishes;
never let a kept request extension or admitted request own that span. Check the
bounds before each poll of the source and again before accepting the frame,
end or error it returned, since a poll can outlast them; start an unarmed
idle wait at the start of the poll that begins it, so synchronous work in that
poll counts, reporting that bound
and destroying the rejected answer inside the protected ending, with the source.
Treat an empty data frame as no progress: Hyper discards it and polls again
without yielding, so destroy it under protection, keep or start the idle wait,
and wake the task before yielding; ask the source for its end only after
destroying the frame, check both bounds after that destruction, before
asking, because an expired body asks its source nothing more, and again
after the query, which are application code like the poll, and only then end
the body at once if it has ended. Register for forced cancellation and the nearer bound only when the source is
pending. End a library-ended body with an error, never `None`. Poll, query and
destroy the application's body under the dispatcher current at the hand-over;
emit the completion event and release the request span under the request's
dispatcher: the one the published span itself names, so span and subscriber
cannot disagree, and, where there is no such span (none enabled, or the
observer finished before a start that is then refused), the one admission
recorded beside the correlation, upgraded from a weak handle, else the one
current at the hand-over. Never keep a strong dispatcher in the shared
observation state, the admission record or any other copyable request
extension, and release the request's when the body ends: four review rounds
each found a defect in that (it reached other requests with copied
extensions, liveness did not prove provenance, and it kept the subscriber
alive, twice; ADR-008, second assessment of 2026-11-18). Nest
the body's destruction inside that dispatcher, because
closing a span releases its parent through the current default and a handler
may have switched subscribers before the hand-over. Emit the event once, before application
destructors, without error contents. Keep `BodyBudget` validated and `BodyScope`
without a public constructor, and do not claim the bounds for a peer that is
not reading. `tests/streaming.rs` and `tests/streaming/` cover the owner on a
paused clock and over real sockets.
Canonical probes accept only validated `ProbePath`
values, and duplicate paths must fail through the boundary's sanitized
configuration error before Axum routing. The canonical guarded builder must
retain route identities through route, merge and typed nesting; do not admit an
opaque nested service whose routes cannot be inspected. Awaited assembly must
reject any guarded route that can match a reserved probe path by querying only
the inert retained inventory or an admitted router's inspection copy, without
polling application code. A router built outside `GuardedRouter` joins only
through `GuardedRouter::from_router` with a `RouteInventory`. Learn its routes
only through an inspection copy whose every route, method fallback and fallback
is replaced by a library reporter; never call the router itself to validate it.
Reject a declared pattern unless a path of it reaches the route registered with
exactly that pattern, and keep the pattern parser accepting exactly the patterns
the pinned Axum router registers. Never merge an admitted router into the
native router: offer it only requests that reach the native router's root
fallback, where no capture has been added, keep the default group's fallbacks
behind that dispatch, serve it, inside its group's policy and its own observer,
only for requests its inspection copy routes to a declared pattern, and keep its
declared patterns disjoint from probes, other groups and its own group's other
routes. Offer a request only to the admitted routers that the declared-pattern
index names, in admission order: the index may name a router whose undeclared
route takes the path, but must never omit one whose declared pattern matches,
and naming never replaces the inspection copy's actual-match check. Keep index
lookup and teardown stack bounded by the 25-capture limit, never by the number
of literal segments in a declared pattern or request path. Prepare
each admitted router, inspection copy and moved fallback router once at
assembly so requests never rebuild their layers, and leave native routes to
Axum's own preparation. Do not
reintroduce raw probe patterns. Route groups keep one fixed order: correlation
and the single observer outermost, then per group the private-response headers,
admission with the group budget, mutation checks on non-safe methods, and the
application's layers. Only the default group owns root or nested fallbacks and
is merged last. A boundary may instead select one rendered fallback outside
admission, reached only after all native and declared routes fail to match.
Reject combining it with a declared guarded fallback. Renderers receive no body
or private ownership state; prefix selection and response headers are application
policy, using PrivateResponsePolicy::apply when appropriate. Matched method
fallbacks remain guarded. Group routes must not share a request path in any method; keep
overlap decisions confirmed by native routing of each pattern alone when its
witness survives request URI construction unchanged; otherwise reject the
overlap before native merging. Update
the pattern analysis and its Axum comparison test whenever the Axum or matchit
pin changes, together with the declared-pattern index and its native-routing
comparison. Apply `low_level::observe_http` after
assembling routes/fallback; use `low_level::request_admission` inside it. If
generated correlation is required, `low_level::operational_http` must be outside
admission, `request_scope`, deadlines, authentication and any other
short-circuiting middleware. Keep the eleven relocated helpers, `RouterClient` and `ForcedCloseIo` out of the crate
root: a root alias would make a known-invalid composition look equivalent to the
protected path, which ADR-010 forbids. `AssembledHttp` must keep exactly two
outcomes, and `InProcessClient` must keep its router private, implement no Tower
service and add no route, layer or serving conversion. Prepare that router once,
with the same `Router::with_state(())` preparation the pinned Axum
make-service conversions perform, and recheck the pin when it changes. An
in-process response is not serving evidence; keep real socket and TLS tests.
`InProcessClient::request` accepts only an arrival-shaped request. At entry,
before the router, any layer or application code is polled, it refuses the
whole request when its extensions carry any of the four public Axum routing
records: the path-parameter record read through `RawPathParams` (any result
except `MissingPathParams`, so a new rejection fails closed), `MatchedPath`,
`NestedPath` or `OriginalUri`. Use only public Axum and `http` APIs for that
check: no private-layout tricks, no length heuristics, no stripping or repair,
and no second entry point or `Result` variant. Refuse the same way a request
carrying one of the crate's own private request records, through
`correlation::carries_private_record`. Both functions are generated from the
one `private_records!` list in `src/correlation.rs`; add a new private request
record there, with its fixture in `src/correlation/tests.rs`, name it in the
one documented list in `InProcessClient::request`'s rustdoc (other documents
refer to that list rather than repeating it), and never add a public type to
it: a public value is a caller's choice. No test proves the list complete:
the fixture test covers only listed types, so check every new request
extension a layer inserts against the list in review (`batter-o47m` tracks an
enforced insertion path). Keep refusing a live
request that an outer Axum router or one of the four record-writing
`low_level` wrappers forwards whole; it carries that dispatch's records.
`request_admission` alone writes only public values, so its forwarded request
is accepted (`batter-nff2.1`). Do not describe the rebuild migration as
preventing serving: a router that rebuilds into the client can still be
served. The refusal is
`render_infrastructure_failure(HttpFailure::Internal, None)` with the
`InProcessRefusal` response extension, which has no public constructor or
field, plus one static ERROR event with no request-derived field; it has no
completion event or correlation header. The marker is `Copy`, so a handler can
put one it read from an earlier refusal on its own response: remove it from
every dispatched response before `request` returns, keep every other response
extension, and let only the refusal path leave `request` carrying it.
Application extensions such as
`ConnectInfo` stay accepted untouched. Recheck that every Router-dispatched map
still carries a detected record, and that Axum's private nested matched-path
record is still written only with the path-parameter record, whenever the
Axum or `http` pin changes; they are verified for Axum 0.8.9 only, and the
dependency requirement admits later 0.8 releases. The check, the refusal and
the marker removal live once, in `low_level::RouterClient::request`;
`InProcessClient::request` delegates to it, and so does every other in-process
transport in this workspace, including
`batter_runlimit::http::TestClient`. Wrappers that hold an
`InProcessClient` or a `RouterClient` inherit the check by delegating; do not
duplicate it there or give the marker a second constructor. `RouterClient`
establishes nothing about its router's composition, so keep it out of the
crate root and never let it convert into an `InProcessClient`. The outermost observer owns
emission and nested observation entrypoints perform only their other duties.
Do not log cause contents or untrusted request fields. `operational_http` must
replace inbound header, Tower and adapter identities before observation and must
replace inner response IDs. Keep typed server correlation on completion events
when INFO spans are disabled. Construct test dispatches through private
`test-support/dispatch.rs`; its OFF-filtered inert registration must not enable
macros before the first real dispatcher rebuild or change thread/global selection.
This includes raw subscriber arguments converted implicitly by `with_subscriber`.
Readiness defaults: Starting/Draining INFO; dependency failures while Ready and
Stopped WARN. Existing status-only probes and Problem JSON remain compatible.
Carry the foundation `ReadinessDecision` in response extensions; do not recreate
lifecycle/health classification or accept a broad `HealthStatus` as a failure.
ReadinessPolicy::lifecycle_only uses no dependency monitor; lifecycle and
application conditions still constrain the foundation decision.
Application readiness conditions narrow that foundation decision; never evaluate
them in the adapter. A probe renderer chooses only the body and headers: apply
the readiness status, decision extension and severity, or the liveness 200
and default severity, after it returns so no renderer can alter them, and reserve a rendered probe's
path in the same duplicate and guarded-route checks outside admission.
A selected probe response policy must stay a response-header choice: layer it
around the probe routers only, never with `route_layer`, which would skip the
method fallback the selection exists to cover, and never in a way that changes
probe status, the rejection's `Allow` header, the readiness decision,
correlation, observation or the admission boundary. Keep it opt-in, keep it off
guarded routes and unmatched paths, and recheck `MethodRouter::layer` when the
Axum pin changes.
Keep `readiness_status` and `default_readiness_level` as the canonical reusable
adapter mappings. The unready payload is named `ReadinessUnreadyReason`; do not
introduce a `ReadinessReason` alias or re-export. Pre-cutover extension lookups
must fail loudly rather than compile and miss the new decision extension.
Observation severity overrides are explicit response extensions, independent of
admission. Preserve actual status/outcome and the default WARN for dropped
futures. No application callback belongs in the observation guard's destructor.
Use the shared metadata filter for probes, failure/interruption renderers and
browser rejections. Removing only the quota writer leaves cloned metadata able
to replace the original observer's facts through ordinary middleware redispatch.
Admission records the admitted request only inside the operational wrapper that
owns the request, with the identity from that wrapper's private marker, never
the public `CorrelationId` extension. Keep the record's type private, keep
`AdmittedRequest` without `Clone` or a public constructor, read only the record
in its extractor, never raw extensions, and keep its rejection the sanitized
`HttpFailure::Internal` response. The renderer filter must drop the record so
redispatched metadata is never admitted. Raw `OperationContext` and
`RequestInterruptionResponder` extensions stay for adapters and existing
handlers; do not document them as the handler path.
Keep sanitized HTTP completion fields on the event independently of span filtering.
The all-targets test gate includes the example's live readiness tests and requires
loopback socket permission. Preserve both enabled-event and filtered-event assertions.
Select execution/event context once at first poll, retaining the HTTP span or its
available application parent. Never discover a fallback parent at Drop or record
HTTP fields into the application span. Handler panics propagate; an unwind before
a response is observed as dropped, with no invented status or logged panic payload.
Browser origins come only from validated operator configuration, never Host or
forwarding headers. Scan every Cookie field and reject target ambiguity. Present
cookies on the canonical path only through `BrowserCredentials`, decided by the
group's gate from the arrival method before application layers; never derive
the decision from a header the browser may omit, and never let an unchecked
group's mutation present them without the `ApplicationChecksMutations` waiver. Keep
cookie/url dependency types private. Mutation checks are browser signals, not
authentication or complete CSRF protection. Apply one `PrivateResponsePolicy`
layer, or the same-origin compatibility `private_response`, outside application
rejection middleware and inside `low_level::observe_http`; an outer short-circuit cannot
be retroactively decorated. Keep `no-store` and `nosniff` fixed, keep the
referrer choice limited to policies that send nothing cross-origin, and never
weaken an existing all-`no-referrer` field.

## Common commands

Run from the workspace root:

```sh
cargo test -p batter-axum --locked
cargo build -p batter --features axum --example http_service --locked
python3 scripts/smoke_http.py --binary target/debug/examples/http_service
python3 scripts/test_matrix.py workspace
cargo bench -p batter-axum --bench declared_dispatch --locked
```
