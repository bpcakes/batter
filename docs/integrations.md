# Integration ownership contracts

The `batter-axum`, `batter-sqlx`, `batter-runledger`, `batter-runlimit` and
`batter-otlp` adapters, the experimental `batter-outbound-http` exchange, native SQLx
lifecycle example and unpublished reference command package exist in this snapshot. The latter
composes pinned native upstream APIs in an atomic producer and explicit live probes; see the
[compatibility manifest](reference-compatibility.md).
Runlimit, Runledger, and postgres-test-harness are not dependencies of the
library/test-support crate. The contracts below govern composition; they do not advertise unimplemented
APIs. Delivery scope, acceptance tests and dependencies live in [Beads](roadmap.md).

PostgreSQL integrations require PostgreSQL 18 or later. Pass a validated
`PgSessionTimeouts` to `PgSessionProfile::new` to declare the statement, lock,
idle-in-transaction and total transaction limits. To keep a limit previously
inherited from PostgreSQL, pass its value explicitly. `PgSessionTimeouts::disabled()`
overrides all four settings with `0ms`.

## Facade feature selection

Applications can use `batter` as the single public import root. Its default
feature set is empty and re-exports the foundation from `batter-core`. Select
integration namespaces explicitly:

| Facade feature | Public path | Selects |
| --- | --- | --- |
| `at-rest` | `batter::at_rest` | `batter-at-rest` |
| `axum` | `batter::axum` | `batter-axum` |
| `metrics` | `batter::telemetry::metrics` | Core bounded metric recording |
| `otlp` | `batter::otlp` | `batter-otlp`, `metrics`; export through protected service completion |
| `outbound-http` | `batter::outbound_http` | Experimental `batter-outbound-http` with its `operation` bridge (`send_in`) |
| `sqlx` | `batter::sqlx` | `batter-sqlx` |
| `runledger` | `batter::runledger`, `batter::runledger::native::{core, postgres, runtime}`, `batter::sqlx` | `batter-runledger`, `batter-sqlx`, the three native Runledger libraries |
| `runledger-test-support` | `batter::runledger::test_support`, `batter::runledger::native::test_support` | `runledger`, the adapter's worker-free handler drive, plus Runledger's own PostgreSQL test support |
| `runlimit` | `batter::runlimit`, `batter::runlimit::native` | `batter-runlimit`, `runlimit-core` |
| `runlimit-memory` | `batter::runlimit::memory` | `runlimit`, plus `runlimit-memory` |
| `runlimit-postgres` | `batter::runlimit::postgres`, `batter::runlimit::attempts`, `batter::runlimit::grants`, `batter::runlimit::maintenance` | `runlimit`, plus `runlimit-postgres` and `batter-sqlx` |
| `runlimit-axum` | `batter::runlimit::http`, `batter::axum` | `runlimit`, `axum`, the protected quota-before-body assembly |
| `runlimit-native-http` | `batter::runlimit::native_transport::http` | `runlimit`, plus `runlimit-http` |
| `runlimit-native-axum` | `batter::runlimit::native_transport::axum` | `runlimit`, plus `runlimit-axum` |
| `test-support` | `batter::test_support` | `batter-test-support` |
| `sqlx-test-support` | `batter::sqlx::test_support` | SQLx adapter fixture support plus generic support |

Every native namespace above is the native package itself, so a type reached
through the facade and through a direct dependency are one identity. One `batter`
dependency therefore needs no direct native-package declaration and no `[patch]`;
the [single-dependency recipe](reference-compatibility.md#single-dependency-recipe)
records the executed acceptance evidence. `runledger-tui` is a binary-only
package and has no namespace.

Reachability is not ownership. Runledger keeps durable job policy, persistence,
scheduling and descendant supervision; Runlimit keeps policy validation, key
derivation, storage and migrations. A native namespace is a deliberately weaker,
low-level path whose caller obligations are documented on the module:
`batter::runledger::register_in` still owns registering inert preparation,
observing initialization, requesting shutdown within a budget, classifying the
settlement and ordering dependency cleanup, and `batter::runlimit::http` still
owns authenticated quota-before-body assembly. `native_transport::axum` leaves
subject derivation, rejection mapping and response selection to the application
and acquires no operation deadline, admission ordering or telemetry from the
foundation; `native_transport::http` serializes an unstable Internet-Draft header
set. `runledger::native::test_support` and `runledger::test_support` are test-only
and must not be selected in a deployed graph. These namespaces authorize no change to native runtimes, storage,
policy or lifecycle ownership.

`at-rest` re-exports the standalone, synchronous `batter-at-rest` package with
the same type identities. Direct `batter_at_rest` use remains supported and
does not select `batter-core` or a runtime. The optional leaf retains its
own copy of the [MIT license](../crates/batter-at-rest/LICENSE), including when
selected through the facade. Cargo feature unification means applications must inspect their complete
resolved graph; facade feature checks do not establish a security boundary.
See the leaf's [integration obligations](../crates/batter-at-rest/README.md#security-and-lifecycle-boundary)
for authoritative context, bounded work, and fenced rotation persistence.
`outbound-http` re-exports the standalone `batter-outbound-http` package and enables its
`operation` feature, so `PreparedRequest::send_in` takes an `OperationContext`.
It also adds the package's client TLS stack to the application's graph: rustls
with the *ring* provider and the operating system's certificate verifier.
Direct `batter_outbound_http` use with default features selects no `batter-core`; see
the [outbound adoption contract](#outbound-provider-exchange-experimental-transport-evidence).
`runlimit-memory` and
`runlimit-postgres` forward the existing native
error bridges plus their own native backend through `batter::runlimit`; neither
selects the other backend or HTTP. `runlimit-axum` enables `batter::axum` and
`batter::runlimit::http`. The two native transport features select neither:
`runlimit-native-axum` resolves the Axum crate its native layer needs without
`batter-axum` or the protected assembly, and `runlimit-native-http` resolves no
transport framework at all. `runledger` also enables `batter::sqlx` because its
protected transaction bridge requires `PgSession`; native SQLx selected only by
`runlimit-postgres` does not expose that namespace. `axum+runlimit` does not
expose the Runlimit HTTP module. Native versions, TLS/runtime settings, storage,
fixture provisioning, and policy remain owned by the adapter or upstream package.

The facade feature proof runs in temporary external workspaces because the
workspace's all-feature build unifies optional dependencies. The bounded
runner checks every declared feature, the representative unions, graph
optionality, focused disabled imports, and one direct/facade identity fixture.
Each consumer still resolves its own manifest and lockfile. Compiled artifacts
persist in a compiler-specific `facade-features` subdirectory of Cargo's resolved
target directory; sharing that cache does not share dependency resolution or
accept a previous command's result. Disabled imports and rejected completion
patterns must produce their expected diagnostics on every run, including with
a warm cache. It also proves each native namespace's identity against a direct
dependency on the same package, and that each namespace is absent without its
feature.
The direct Runlimit runner separately enumerates every combination of the
adapter's five features.
The direct-package consumer checks are also retained: they prove direct-path and
cross-path identity, which the single-dependency check deliberately does not.

## Axum: implemented, with a deliberately small boundary

The real HTTP/1.1 [lifetime suite](../crates/batter-axum/tests/http_lifetime.rs)
registers the native serving future with lifecycle supervision, as the executable
does. Ordinary drain directly drives graceful shutdown. Handler admission,
response construction, body transmission, socket closure and direct server
completion are separate observations. The serving result does not aggregate
connection errors, and aborting the serving wrapper does not join spawned
connections. Pending streaming work can survive that report; dependent cleanup
is conservatively skipped after the unsafe direct exit. Full-disconnect tests
cover the resolved transport, not immediate universal propagation or write-half
closure. [ADR-008](adr/008-http-transport-ownership.md) records the measured
contracts.

Import `ResponseConstructionBudget`, `RequestPolicy`, `ReadinessPolicy`,
`ProbePath`, `GuardedRouter` and `HttpBoundary` from `batter_axum`. Validate the fixed server budget and
each literal probe path before
composition, then pass the retained witness and the supervisor's
`OperationAdmission` projection to the infallible policy constructor.
`HttpBoundary::new(policy)` mounts liveness and readiness probes outside
admission, applies admission to every guarded route plus its default, custom,
nested and method fallbacks by default, and installs server correlation with the single
HTTP observer outermost; the caller cannot reorder those layers. Build guarded
routes through `GuardedRouter`, whose route, merge and typed-nesting operations
retain an inert identity inventory; opaque nested services remain outside this
protected path. Await `assemble`: it rejects inventory routes matching a
reserved probe path before Axum merge, without polling application code. Observation
covers public probes without admission and covers guarded fallbacks plus
rejection responses inside admission. The individual
middlewares remain available for compositions the boundary cannot express. Domain
services receive their own dependencies through State/FromRef/constructors.
Guarded handlers and route layers extract `AdmittedRequest`, which carries the
request's `OperationContext`, its generated `CorrelationId` and the admission
policy's `RequestInterruptionResponder`. Only admission inside the operational
wrapper creates it, and no application layer can construct, insert or replace
it. Extracted anywhere else, for example on a route added after assembly, it
answers `AdmittedRequestRejection`, the sanitized 500 Problem JSON of
`HttpFailure::Internal`, instead of Axum's missing-extension text. The native
extensions are still inserted for Batter's adapters and existing handlers, but
they are ordinary replaceable values; applications should not read them.

Declare route sets with a different budget or browser posture as named
`RouteGroup`s through `with_group`; the routes passed to `assemble` are the
`default` group and alone own guarded fallbacks. Each group carries a `GroupPolicy`: its
`RequestPolicy` and an optional `BrowserPolicy` whose `PrivateResponsePolicy`
headers sit outside the group's admission and whose `MutationPolicy` checks, with
an application renderer, sit inside it for every method except GET, HEAD,
OPTIONS and TRACE. Application layers on a group run inside both. Assembly
rejects groups that can match one request path and probes that any group can
match, with sanitized errors and without polling application code.

A router built by another router builder, for example an OpenAPI router
converted with `Router::from`, joins through
`GuardedRouter::from_router(router, RouteInventory::new(patterns)?)`, as a named
group or inside the default group. Assembly routes a path of every declared
pattern through a library-owned inspection copy of that router and rejects the
inventory unless the path reaches the route registered with exactly that
pattern, rejects any of its routes that matches a probe path, and applies the
overlap rules to the declared patterns, which must also not overlap the other
routes of their own group. At request time only requests that the router would
send to a declared pattern reach it, inside its group's policy; undeclared
routes and its own fallbacks never serve. No OpenAPI-builder dependency is
involved; the application supplies the inventory.

For a stable not-found envelope during startup and drain, use
`with_rendered_fallback(render)` instead of declaring a guarded fallback. This
synchronous renderer takes filtered request metadata and returns application
status, body and headers outside admission, inside correlation and observation.
Use `PrivateResponsePolicy::apply` when the application's prefix policy calls
for private headers on unmatched paths. Groups do not select policy for an
unmatched path. Assembly rejects combining this mode with a guarded root or
nested fallback; matched routes and their method fallbacks remain guarded.

Serve the application's own probe bodies, for example OpenAPI-documented JSON,
through `with_rendered_liveness(path, render)` and
`with_rendered_readiness(path, readiness, render)`. The boundary still owns the
path, its outside-admission placement and every probe-collision check. The
readiness renderer receives one fresh `ReadinessDecision` and the request
metadata, including the generated `CorrelationId`, and returns the body and
headers; the boundary then sets the status and completion severity (200 with
the default INFO for liveness; `readiness_status`, the decision extension and
the policy's severity for readiness), so a renderer cannot change what the
orchestrator or the completion event sees.
Add application readiness requirements, such as held key leases, with
`ReadinessPolicy::with_condition(ReadinessCondition::new(name)?, check)`: a
synchronous check of state the application already holds that can only turn a
ready decision into `ReadinessUnreadyReason::Condition(name)`.
When no continuous dependency probe exists, construct the policy with
`ReadinessPolicy::lifecycle_only(lifecycle)`; it creates no dummy monitor and
still requires lifecycle Ready and every application condition. This asserts
no dependency observation, not healthy remote connectivity.

Import browser-carried credential mechanics from `batter_axum::browser`.
`BrowserOrigin` validates trusted HTTPS or explicit loopback configuration;
`BrowserCredentials`, extracted where the route group's `BrowserPolicy`
accepts ambient credentials, scans every Cookie field for one exact target
(`low_level::read_unchecked_cookie` reads any header map without that decision);
`BrowserCookie`
appends fixed host-only/root-path set and removal fields; `MutationPolicy` checks
configured exact Origin/custom-marker signals with optional Fetch Metadata on
origin-only policies, automatic strict same-origin Fetch Metadata on every
marker policy, and an optional JSON guard; one `PrivateResponsePolicy` layer
applies fixed no-store/nosniff headers with a typed same-origin or no-referrer
choice to inner responses, and `private_response` keeps the same-origin
default. Applications still own credential/token meaning, account and session
state, authorization, CSRF-token design, CORS/proxy trust, route selection,
revocation, and response rendering.

Apply observation after every route/fallback is assembled: Axum's router layer
runs after routing and only covers existing routes. A later-added route bypasses
it; a service wrapper outside routing has no matched route template at entry.
Place rejecting/status-changing middleware inside observation so its response
is covered. See the [compiling composition example](../crates/batter-axum/src/lib.rs)
and [HTTP example](../crates/batter/examples/http_service.rs).

`with_failure_renderer` maps middleware failures into an application-owned
envelope using a snapshot of request parts. Trusted correlation middleware must
run outside it; never assume raw inbound headers are trusted. Application
handlers select their own domain mappings. The HTTP example opts into the
standard infrastructure renderer for both handler and admission failures, with
matching generated request-ID headers/body fields. Readiness requires
all registered components to acknowledge startup before traffic is admitted.

`RequestPolicy` retains one combined readiness/deadline policy. The independent
observer requires neither that policy nor lifecycle state.
`low_level::request_scope` keeps the combined observation/admission behavior for
compatibility. The deliberately caller-ordered middleware and registration
helpers live only in `batter_axum::low_level` (`batter::axum::low_level`), with
no crate-root aliases, and each documents the obligation it leaves with the
caller. Only the outermost
observer emits a completion event; observation and operational ownership use
distinct request extensions, so a plain outer observer cannot suppress inner
server-generated correlation while stacked observers cannot duplicate HTTP
events. Admission and deadlines do short-circuit: `low_level::operational_http`
must be outside `request_scope`, `request_admission` and other rejecting middleware if
every outcome requires its generated identity. All entry points use
`batter::telemetry::with_current_dispatch` inside their async bodies to preserve
first-poll capture and full future/span destruction under the captured dispatcher.
The response-construction boundary excludes later body polling and destruction.
Observation also retains the enabled HTTP span or available application span at
first poll. It reuses that context for execution and completion parenting even
when later polling/destruction occurs under another request. For example,
`RUST_LOG=info,batter=warn` retains identity from an enabled outer application INFO
span while disabling the HTTP INFO span. Sink-specific filters still control
visible context; HTTP field recording never modifies application span fields.

Severity policy is also independent of admission. Return an Axum
`Extension(HttpObservationLevel(tracing::Level::INFO))` alongside a response to
select INFO for an application-identified expected readiness failure. Inner
middleware can insert, replace or remove this response extension. Keep the actual
503 and `server_error` outcome; alert rules must distinguish probe traffic if
those fields drive alerts. Status-only probes and unannotated responses retain the
WARN-for-5xx/INFO-otherwise defaults. No response means no override: dropped
futures retain WARN. The HTTP example selects INFO for Starting/Draining probe
responses through `ReadinessPolicy`, leaving Stopped and unhealthy-dependency
probes while Ready at WARN.

`HttpBoundary::with_probe_response_policy` gives every probe response a
selected `PrivateResponsePolicy`, including the method rejection that answers
an unsupported method before any renderer runs; a group's `BrowserPolicy` does
not reach probes, which sit outside every group. The boundary installs it
around the probe routers during assembly, so a private surface needs no
post-assembly layer. It selects headers only, leaving status, the readiness
decision, the rejection's `Allow` header, correlation, observation and the
admission boundary unchanged, and it is opt-in and scoped to probes.

Assembly is sealed: an `AssembledHttp` is registered for protected serving or
consumed with `in_process()` into an opaque cloneable `InProcessClient` whose
`request(&self, Request<Body>) -> Response` dispatches through that exact
boundary. The client keeps its router private, implements no Tower service, and
offers no route, layer, conversion or serving method, so nothing can land
outside the observer and neither value can reach `axum::serve`. It prepares the
router once with the same preparation pinned Axum performs for a served router,
then clones it per request, and polls each request inside the caller's task
under the boundary's existing dispatch and observation ownership, spawning
nothing. It accepts only an arrival-shaped request: a request whose extensions
carry an Axum routing record from an earlier dispatch (the path-parameter record
that `RawPathParams` reads, `MatchedPath`, `NestedPath` or `OriginalUri`), or
one of the adapter's own private request records, is
refused whole at entry, before any layer or handler runs, with the sanitized
`HttpFailure::Internal` infrastructure response carrying the
`InProcessRefusal` response extension and one static ERROR event, and no
completion event; the client removes that extension from every response it
dispatched. Copy application extensions by type into a fresh request
instead of cloning a whole extension map, and rebuild a request another Axum
router dispatched instead of forwarding it whole. The check lives in
`low_level::RouterClient`, the lower-level in-process transport over a
caller-composed router, which the protected client delegates to; Runlimit's
test transport holds one too. `RouterClient` establishes nothing about its
router's composition and cannot become an `InProcessClient`. An in-process response establishes
response construction only; keep real socket and TLS tests for serving.

Keep authentication, authorization, request body limits, CORS, TLS, proxy trust,
trace-header validation, tenant resolution, and user admission policy external.
Choose middleware order deliberately: Batter's timer starts inside its middleware,
not before an outer queue. The example is GET-only and not an upload/streaming
security template. See [guarantees](guarantees.md).

`AssembledHttp::register_in` registers a boundary-assembled router through
constrained startup authority; `low_level::register_http_in` accepts a plain
bound listener and initialized `Router` for compositions outside the boundary.
Its opt-in companion `low_level::register_http_with_connect_info_in` accepts the
same arguments and installs native
`ConnectInfo` for direct-peer admission middleware and handlers.
For a `TcpListener`, and for a TLS listener over TCP, that is
`ConnectInfo<SocketAddr>`: the address and port come from the accepted TCP socket
and forwarded headers do not
select identity. Behind a proxy this is the proxy address. Authentication and proxy
trust remain application-owned. `low_level::register_http` keeps its exact
`&mut Supervisor` signature for the lower-level path. All three register a
direct critical component through the adapter's own serving implementation. It acknowledges startup on its first task poll; bind
errors remain in owned `Startup`. Registration failure and abandoned startup
release the listener. Native Axum accept errors are retried internally.
Every listener helper accepts any `axum::serve::Listener`, so an application-owned
TLS listener serves the same assembled boundary through the same lifecycle. The
listener keeps binding, certificates, protocol versions, ALPN, client-certificate
rules, handshake concurrency and accept retry. Batter adds no serving TLS
dependency and installs no crypto provider; the client TLS stacks of
`batter-outbound-http` and `batter-otlp`'s exporter configure no listener. Drain
destroys the accept in progress, including a handshake
awaited inside it, and releases the listener before awaiting connection
completion. A listener that spawns handshakes instead of polling them inside
`accept` leaves detached descendants that registration does not join.
The server uses with_graceful_shutdown and waits for it to finish
while dependencies remain alive. Aborting that wrapper is not accepted as proof
of transitive child termination; resource finalizers are conservatively skipped.
The process smoke remains a startup/signal/response check. The separate
[HTTP/1.1 lifetime suite](../crates/batter-axum/tests/http_lifetime_observations.rs) observes
uploads, response streaming, established keep-alive connections and disconnects
through drain/cancellation/abort. Its test-owned socket instrumentation and held
shutdown signal are fixture controls, not adapter API. [ADR-009](adr/009-http-lifetime-observations.md)
records why a normally returned server can permit cleanup after forced request
cancellation, while an aborted wrapper leaves body/socket ownership uncertain and
requires skipped cleanup. The direct result does not aggregate connection errors.

`low_level::operational_http` is an opt-in replacement for an outer `observe_http` plus identity
glue. It composes exactly one existing observer inside server UUID correlation.
Tower HTTP's native UUID generator is used directly; its header-preserving setter
is unsuitable at an untrusted boundary. Incoming x-request-id values, Tower
RequestId and previous CorrelationId extensions are replaced, as is any inner
response ID. Admitted handlers read the ID from `AdmittedRequest::correlation_id`
and renderers from their request metadata, for explicit downstream metadata;
this is never authentication or authority. HTTP completion fields include the ID
even with INFO spans disabled; native operation spans retain their normal filter
semantics. Existing custom identity/observe_http and request_scope remain valid.
A plain observer can wrap `operational_http`, but `request_scope` is supported
only inside it because admission rejection and deadline expiry can return
without polling inner middleware. Nested operational/quota wrappers still share
one completion event and one server-generated correlation identity in either
of their orders.

`RequestPolicy::with_infrastructure_json` explicitly selects the shared
code/message/request_id envelope. `render_infrastructure_failure` offers the same
mapping to handlers. Neither changes legacy Problem JSON; a later custom renderer
wins. No domain error or schema/codegen dependency moves into the adapter.

Foundation `ReadinessEvaluator<E>` combines `HealthReader<E>` with
`LifecycleStatus` without probing. It explicitly classifies each broad health
observation into `DependencyReadiness`, then returns `ReadinessDecision::Ready`
or `Unready(ReadinessUnreadyReason)`. A dependency reason accepts only
`DependencyUnreadyReason`, never Healthy. `ReadinessPolicy<E>` wraps that evaluator
for Axum; mount `low_level::dependency_readiness::<E>` outside admission. The empty-body
200/503 response carries the typed decision and a separate severity extension.
Unknown, probe-failed, probe-timed-out, stale and stopped-writer dependency states
are unready; Starting/Draining default INFO, Stopped/dependency failures default
WARN. Reuse `readiness_status` for the adapter's 200/503 mapping and
`default_readiness_level` when a `with_level` callback overrides only selected
decisions. Response extensions contain `ReadinessDecision`; import
`ReadinessUnreadyReason` from the foundation only to match its unready case. The final
lifecycle read overrides cached health on observed drain; this decision is not
atomic with subsequent transitions. `with_condition` adds an application
condition, named by a validated `ReadinessCondition`, that is asked only after
the dependency is ready and before the final lifecycle read; an unsatisfied one
yields `Unready(ReadinessUnreadyReason::Condition(name))` with 503 and WARN by
default, and none can make an unready lifecycle or dependency ready.
`RequestPolicy` separately accepts `OperationAdmission`, which can create only a
readiness-gated downward-cancelled operation context. Neither policy retains
`ShutdownHandle` or can request shutdown or approve readiness.

The [HTTP composition root](../crates/batter/examples/http_service.rs) deletes
its local ID, renderer, readiness and serve implementations in favor of these
helpers. Authentication/metadata policy remains application-owned.
[Real socket tests](../crates/batter-axum/tests/operational/serving.rs)
prove graceful startup/drain and demonstrate an outstanding stream surviving
wrapper abortion with cleanup skipped; they do not establish a general body,
WebSocket or disconnect ownership contract.

The reference consumer assembles its routes through `HttpBoundary`, so requests
pass `operational_http -> request admission and deadline -> direct-peer
metadata -> bearer authentication -> handler`. The boundary owns the first two
positions; the metadata and authentication middleware are route layers of the
application's `GuardedRouter`, and the body limit is a guarded layer inside
them. The repository owner selected admission before
authentication on 2026-09-28, matching Runlimit's authenticated assembly. A
draining or not-yet-ready process therefore answers with the admission
rejection, 503 `service_unavailable`, before any authentication work, where the
earlier composition answered a request without credentials with 401.
Authentication runs within the request deadline, and unmatched paths reach the
guarded 404 fallback only after admission instead of a bare 404 outside it.
Authentication before admission is not a canonical composition. Its `TrustedPeerPolicy` has one explicit mode:
trust the IP from native `ConnectInfo<SocketAddr>` and ignore every forwarding,
trace and client request-ID header. The application-owned `http::register_in`
operation assembles that boundary and registers it with
`AssembledHttp::register_with_connect_info_in` together; the production root does not make
an independent transport-registration choice. Serving settings pin this policy
in code and carry it through preparation; no environment setting selects a trust
mode. The lower-level `in_process_client` awaits the same assembly, consumes it
with `AssembledHttp::in_process` and wraps the adapter's opaque
`InProcessClient` in a non-service type that requires a synthetic peer for every
request; it owns insertion of the exact `ConnectInfo<SocketAddr>` and exposes
neither the adapter client nor a router. It delegates every request to the
adapter client, so it inherits that client's refusal of requests carrying Axum
routing records or one of the adapter's own private request records.
A synthetic peer is not evidence of a remote client, and an in-process response
is not evidence of serving.
`MockConnectInfo` affects extractor
fallback only and is not read by this middleware. No proxy allowlist/CIDR mode
or forwarded-header parser exists. Liveness and readiness are boundary probes
outside admission and therefore do not require peer metadata. Axum path,
JSON and body-limit extractor rejections remain native transport responses, not
application problem envelopes; the outer operational layer still assigns their
response correlation header.

`TrustedRequestMetadata` carries the shared adapter `CorrelationId` and opaque
direct peer only and intentionally has no public constructor; its middleware
takes that ID from the `AdmittedRequest`. `OwnerId` remains
separate authority selected by the configured
bearer credential, and the handlers' `AdmittedRequest` supplies the request
deadline/cancellation `OperationContext`. Handler and error helpers receive metadata explicitly;
domain/authentication and shared infrastructure bodies use its typed correlation,
while the outer adapter alone sets the response header and records completion.
The public `TrustedPeer` value is the application-owned admission input required
by the downstream Runlimit composition, but no quota identity or grant is
inferred in this stage. Durable persistence remains with
`batter-7g0`; the new Runlimit adapter does not change that reference-service path.

## SQLx: owned transactions and session operations

For atomic application/library composition, use `run_atomic(&pool, async |scope| ...)`.
The runner withholds output until acknowledged completion and owns session retirement.
Its application operations own savepoint recovery and XID validation;
downstream code receives only `PgScopedSql::executor()`. `PgReadOnlySnapshot`
owns generic coherent read-only inspections. See the
[transaction contract](../crates/batter-sqlx/README.md#owned-transactions-and-snapshots).

`PgLease::acquire`, `PgQueryHandle` helpers, `PgDecisionRead` fetch methods and
every `run_atomic*` runner allocate their whole operation once on first poll,
so their futures hold only
arguments and a pointer. Handlers, finite tasks and tests compose them at rustc's
default recursion limit and test-thread stack without local limits, stack
settings or boxing. Runners keep the callback's concrete type (stable Rust cannot
bound an `AsyncFnOnce` future by `Send`) and separately erase transaction birth,
so SQLx acquisition stays out of consumer `Send` proofs. See the
[size and depth contract](../crates/batter-sqlx/README.md#future-size-and-composition-depth).

For a declared session policy, use `PgSessionProfile::new` with
`PgSessionTimeouts` (`PgSessionTimeouts::new` for statement, lock,
idle-in-transaction and total-transaction timeouts together, or
`PgSessionTimeouts::disabled()` when all four are explicitly disabled) and
`PgProfiledPool` on a direct or session-pooled endpoint. The SQLx connection
must keep one PostgreSQL backend for its lifetime. Zero explicitly disables
the selected limit. Pool hooks and
profiled atomic/snapshot checks apply and verify the same declaration, so no
checkout callback is needed. `PgSessionProfile` requires PostgreSQL's
`transaction_timeout` (17+; native evidence uses 18).
Server limits do not replace the cooperative `OperationContext` budget used by
`run_atomic_profiled_in`, and do not prove local lease release or commit outcome.

`batter-sqlx` is independently selected. `PgLease::acquire` bounds acquisition
under an existing OperationContext. Move the lease into the operation future and
run its work through `lease.with_connection(async |session| ...)`: after `Ok`,
Batter executes `ROLLBACK` on that physical connection and returns it only if
the idle-state synchronization succeeds. `Err`, failed or interrupted cleanup,
or a dropped future retires it, so an interrupted query cannot be followed by
pool return. There is no direct pool-return call. Use the consuming
`lease.with_retiring_connection(async |session| ...)` path when every outcome
must retire. `PgSession::executor` is low-level SQL without atomic-result
guarantees. There is no public session `begin` or `PgTransaction`; use `run_atomic`
for writes whose output requires acknowledged disposition. Exceptional manual
ownership is only `low_level::PgAtomicTransaction`. The session exposes no
replaceable SQLx connection. Native execution can issue raw `BEGIN` without changing SQLx's typed
depth; the return-time rollback handles open and failed raw transactions before
the private return proof exists. It is not a general session reset. A lease
retained outside a cancelled future remains the caller's responsibility.

For the last decision before an irreversible external effect, use
`PgDecisionRead::within(&database, &context, maximum, "operation")?` with the
service's `PgProfiledPool`, await one consuming fetch method with one SQLx query
value, and act on its result. A plain `PgPool` does not compile there: its
returned sessions can still hold a raw transaction, which the profiled pool's
release hook rolls back before the session is reused. Profile checks and the decision are separate
autocommit statements. With transaction
or statement pooling the decision can run under a different role or search
path from the one just verified.
The connection never returns to the pool and nothing is awaited after the
result, so neither a pool-return handshake (as after `with_connection` and
`PgQueryHandle`) nor a second statement (as a `with_retiring_connection`
closure allows) sits between the decision and the effect. Pass the query value
as built: one whose arguments were taken through `sqlx::Execute` is refused as
`PgDecisionError::ArgumentsTaken`, since SQLx would run its text through the
simple protocol. Use a positive SQLx statement cache capacity. A zero-cache
checkout retires with `PgDecisionError::StatementCacheDisabled` before the
decision is sent. Bound the size of `fetch_all` queries in SQL. The read buffers
raw rows and invokes mappers only once the entire response succeeds.
Pass an ordinary query or DML statement, not `BEGIN`,
`START TRANSACTION`, `CALL` or `DO`, whose transaction effects the read cannot
observe: SQLx 0.9 exposes no await-free server transaction status, and asking
with another statement would await after the result. Keep the type metadata of bound values trusted (type names, a
deserialized `PgTypeInfo`, a custom `Encode::produces`). SQLx 0.9 interpolates
array element type names unescaped into the lookups by name it runs as simple
queries, before Parse for an argument's own type and between Parse and Bind for
types nested in composite or array arguments. A crafted name can therefore add
commands on the decision connection. A query macro's mapper (`query!`,
`query_as!`) reads columns at build-time ordinals even after a fresh
description. For a known type it skips the runtime SQL type check, so a type
change can cause a decode error or a wrong value. List columns in the expected
order with compatible types, using casts where needed. Where the order can
vary, use distinct SQL aliases and `try_get_unique::<bool>(&row, "approved")`
so an ambiguous name fails before decoding.
A text without a command returns `PgDecisionError::NoCommand`, never
an empty result. Treat an
interruption at `PgDecisionStage::Statement` as an unknown outcome. Use an
ordinary nonlocking `SELECT` for a statement-start comparison of table rows.
Under READ COMMITTED a locking read or conditional write can recheck the
updated target row against an older view of other rows. Applications that
must enforce a cross-row invariant through a write need a concurrency
protocol for that invariant. The read is
one statement, not a transaction, lock or fence: the application still owns the
protocol that keeps its effect correct when the state changes after the read.

SQLx 0.9 ordinary pool return pings before releasing capacity and can wait behind
interrupted SQL. Retirement releases that local accounting immediately, but the
server can keep executing or waiting on a lock. Detached sessions can exceed
`max_connections` and survive completed `Pool::close`; neither is a remote
concurrency bound or termination witness. Reconcile uncertain writes and manage
server-side resource policy in the application. The ignored live regressions
hold an advisory lock, prove replacement work and local close before unlocking,
then independently observe every retired backend disappear.

`SqlxFailure` keeps native causes under fixed Debug/Display. Its conservative
`FailureClass` uses native variants and never authorizes replay. Interruption
remains `OperationError::Interrupted`, separate from native pool timeout or commit
errors. Trusted source-chain inspection and SQLx's own logging can expose native
contents. This adapter adds no database provisioning or retry policy.
`low_level::register_pool_close` retains caller ownership on
registration failure; the caller must explicitly close that pool.

For a pool created inside a Batter owner, reserve its cleanup name first and call
`pool_in(slot, PgPoolOptions, PgConnectOptions, profile)?`. The synchronous return
means the awaited close hook has already been published; it does not mean the database was
contacted. Perform a bounded query or `probe` before readiness.
The returned `PgProfiledPool` shares its immutable policy and physical pool with
`RunledgerDatabase::from_profiled(pool.clone())?`, which rejects fallback schemas
and registers no second finalizer. Construct it inside the protected initializer;
return the database as typed startup output when the running caller needs it.
Different roles still require different pools. Standalone native owners explicitly
use `low_level` constructors and retain their cleanup obligations.

SQLx can begin minimum-connection maintenance during lazy construction, and pool close waits for
accounted checkouts, so join dependent work and release leases before cleanup.
The adapter-owned `owned_pool` example demonstrates this finite `Command` path;
its root calls `start_with_unix_signals()?`, so SIGINT or SIGTERM cancels the
query while the registered pool close still runs.

The [service example](../examples/postgres-lifecycle/src/main.rs), packaged as
`batter-example-postgres-lifecycle`, selects `Startup::scoped(...)
.with_unix_signals("signals")`, which installs listeners before the owner is
returned and removes any initializer reception/handoff obligation. Its
initializer parses `DATABASE_URL` into native `PgConnectOptions`, reserves
`postgres.pool`, calls `pool_in` with native PgPoolOptions and an explicit profile,
and then runs the bounded `probe` under a child of the root startup context; construction alone is
not connectivity. The reference root shares the `pool_in` ownership path but
establishes connectivity by directly acquiring a connection and then initializing
its schema under the overall startup context. The finite retirement command passes
its `CommandScope` slot and native `after_connect` guard to `low_level::pool_in`
unchanged.
`low_level::register_pool_close` and
`register_signals` remain lower-level helpers. Pool sizing,
probe and cleanup budgets remain application choices. Its fixed process diagnostic retains concrete early
errors, the startup cleanup report, or the complete failed shutdown report in its
source chain after `wait_checked().await?`. No database abstraction or generic
transaction retry is introduced.
The example uses SQLx 0.9.0, which requires Rust 1.94 or newer; the workspace
minimum is the pinned Rust 1.100.0. Compiling the
example does not establish pool closure.

Application-owned migration/schema checks happen before readiness. There is no
automatic migration during a health probe. Size pool capacity alongside admitted
HTTP work, Runledger concurrency, harness test admission, and maintenance tasks.
A semaphore bound is not a database-capacity calculation by itself.

Use `batter_sqlx::verification::verify` with the actual serving `PgPool`, its
`OperationContext` and application policy before readiness. Acquisition,
transaction-state normalization, inspection, rollback and lease disposition are
library-owned. Do not substitute owner credentials or duplicate cancellation and
lease-return logic around the checker. Pool session options and serving identity
are preserved. Catalog SQL uses a trusted transaction-local search path, restored
by rollback, so an application helper cannot redirect inspection. Thread the existing context through the application facade;
protected startup internals need no additional exposure.

For applications with separate schema and privilege stages, use
`verify_migrations` with `MigrationPolicy` and `verify_authority` with
`AuthorityPolicy`. Setup credentials can perform migration checks without a
fabricated authority allowance, and missing required ledger privileges can be
reported without reading that ledger. These bounded calls need not share a
transaction with application-specific checks. Their reports disclose different
coverage.

Keep per-profile required and allowed privileges in application policy data.
Required grants describe current-role direct/PUBLIC/INHERIT access; excess checks
include authenticated-login SET/ADMIN potential. Select schema discovery plus
per-kind defaults to catch unexpected supported objects, then use exact object
and PUBLIC overrides for exceptions. Check native application behavior alongside
policy findings; an ACL is not proof of RLS-visible rows or function safety.
The shared implementation bounds catalog rows/bytes, locks a migration ledger
before its snapshot, rejects ledger RLS, and restores local transaction settings
before reuse. It does not migrate, repair grants, or acknowledge remote session
termination. See the [canonical adapter example](../crates/batter-sqlx/README.md#read-only-schema-and-authority-verification).

Use `ExactRoleManifest` when one grouped, application-owned role declaration
should feed both startup verification and an operator-visible grant plan. Compile
once, pass the compiled value to `verify_exact_role` or
`VerificationPlan::exact_role`, and render `compiled.grant_plan()` only at an
explicit operator boundary. Its underlying authority policy is intentionally
private so protected safeguards cannot be dropped. Required
and provisioned privileges enter both outputs; allowed-only ceilings, ownership,
grant options, discovery defaults and PUBLIC policy do not become grants. The
renderer performs no I/O and deliberately omits role creation, revocation,
credentials and transaction control. The application supplies the target role,
the database name only when needed, surrounding transaction text and any global
PUBLIC-schema policy.

Compose the native Runledger and Runlimit requirements into that manifest with
`GrantFragment` instead of hand-maintaining their relation, column and privilege
lists. Build one `FragmentObjectPolicy` per native schema with the application's
own PUBLIC-delivery, row-type and ownership choices, call
`batter::runledger::grants::grant_fragment` and
`batter::runlimit::grants::grant_fragment` with an explicit, non-empty operation
selection, and add each fragment with `ExactRoleManifest::with_fragment`. The
manifest keeps every policy a fragment cannot carry: the current-database
declaration, discovery scope and defaults, role ceilings and the ownership guard.
Appending consumes the manifest, so a rejected fragment leaves nothing partial to
compile, and composing overlapping selections renders one deterministic plan.
Select only the operations the deployment actually invokes: the privileged
full-schema snapshot, durable intent promotion, catalog synchronization and
scheduled dispatch are separate selections, and requeue, replay and recovery
administration, arbitrary reader APIs and history pruning are outside the
supported contract. Adoption is grant-only: rendered statements cannot remove
privileges a provisioned role already holds, including any it reaches through
PUBLIC, so reconcile the existing role separately. See the
[composition example](../crates/batter/examples/grant_composition.rs).

Use `SqlxMigrationManifest` for an exact or installed-subset SQLx 0.9 ledger and
`SchemaInspectionPolicy` for the exact stored `search_path` on every definer in
explicit existing schemas. Unrelated stored settings are accepted only within
the bounded captured configuration inventory. A non-empty `VerificationPlan`
has four independently optional axes: generic authority or a compiled exact role, generic
or SQLx migration inspection, optional schema inspection, and a managed-object
manifest ([below](#sqlx-managed-routines-and-triggers)). Any supported
combination runs in one protected transaction; schema inspection may also be the
required first component under setup credentials. A second component on the
same axis is rejected during plan composition. A migration ledger is a relation;
composition also rejects authority that declares that exact schema-qualified
identity as a sequence, regardless of which axis was selected first. Mutable generic authority
configuration remains an `AuthorityPolicyBuilder`; execution accepts only its
successfully built immutable policy. If the captured database has the opposite
relation kind, retain the ordinary missing-object or missing-privilege finding; discovery still evaluates
the actual object under defaults for its observed kind. Do not reinterpret this
drift as a construction error or combine both kinds in downstream policy data. Opt into
the compiled role's current-database ownership denial when that profile must own
no local object. The generic coverage intentionally does not choose migrations,
provision roles, inspect durable application protocols, interpret SECURITY
DEFINER bodies or trigger execution, or inspect other databases. Exact role
declarations remain local application data even when their compilation is shared.
Reachable superuser or predefined-role capability other than the implicit
`pg_database_owner` leaves the ownership-specific result incomplete because
pinned-role ownership dependencies are not exhaustive. An impossible stored
membership into or out of `pg_database_owner`, a missing database, owner, or
membership role identity, or a malformed retained dependency is likewise
incomplete, not an implicit-owner fact. The verification example's
superuser opt-in disables this narrower ownership conclusion accordingly.
SECURITY DEFINER bodies, extension
semantics and role defaults are explicit unsupported report surfaces; selected
ACLs on extension-owned objects are still checked. Add the corresponding
`AuthorityPolicyBuilder::required_surfaces` value when an application requires one of
those unsupported surfaces; that requested boundary produces `Incomplete`
instead of a passing result. Declared relation policies can explicitly allow
their composite row type's default PUBLIC `USAGE` with
`RelationPolicy::allow_row_type_public_usage`; unexpected row-type ACLs remain
visible when that flag is false. Direct role grants on a row type and standalone
user-defined types remain explicit `TypePolicy` entries.
Automatic array and multirange aliases use their element/range authority; they do
not acquire independent default PUBLIC grants. Requested parameters with hidden
metadata produce `Incomplete` with `ParameterVisibility`, preserving known findings.
Unknown custom-parameter definitions likewise cannot satisfy required privileges;
their conservative potential SET authority remains separate from positive proof.

### SQLx: managed routines and triggers

When private dependencies need application grants at publication, choose
`PgLease::migrate_and_apply_with` and put the existing application owner policy in
its `PgScopedSql` callback. Do not split apply and grants across transactions.
The callback returns `Result<(), E>`; only acknowledged commit returns a manifest
receipt. `ManagedApplyWithError` distinguishes native apply, application refusal,
unconfirmed continuity (retaining any refusal), and managed-state mutation.
Definitions/ledger/PUBLIC policy are rechecked after deferred callback work.
No raw resource, application grant inventory or apply-only entrypoint is exposed.


Keep routine, trigger and constraint trigger bodies as source files the
application edits in place, not as copies restated in migrations. Declare them
in one `batter_sqlx::managed::ManagedObjectManifest`: each `ManagedObject` is
one complete `CREATE OR REPLACE` statement, or for
`ManagedObject::constraint_trigger` one `CREATE CONSTRAINT TRIGGER` statement
without `OR REPLACE`, whose header must name its declared schema-qualified
identity, each `Retirement` explicitly drops an object the
application no longer declares, and `PublicExecute` states without a default
whether Batter revokes PostgreSQL's default `PUBLIC` `EXECUTE`. At setup, call
`PgLease::migrate_and_apply(&migrator, &manifest)` inside the setup operation
budget: it runs the application-selected SQLx migrator and then applies the
manifest in one transaction on the same connection, so objects always follow
the migrations they depend on. There is no apply-only entry point. At readiness,
pass the same manifest value to `VerificationPlan::with_managed_objects` (or
`verify_managed_objects`) under the serving role, which needs only `USAGE` on
the ledger schema and `SELECT` on the ledger.

Batter owns ordering, the ledger, atomicity, the identity check on every
executed statement, the `PUBLIC` policy and read-only verification. The
application owns the source, migration selection, ownership transfer (run its
owner policy after apply), every other grant and provisioning. Apply never
infers a drop: an entry removed without a retirement stays in the database
unmanaged. Changing a routine's return type, `OUT` parameters or input
parameter names, or removing a default, needs a migration that drops it before
the next apply recreates it, and an object that still depends on a routine
retired in the same manifest (a trigger being rebound, or a `BEGIN ATOMIC` body
being edited) blocks the retirement until a later release or a migration.
Managed triggers are always re-created enabled; disabling one is drift.

Declare every constraint trigger that binds a managed routine in the manifest,
never in a migration. A migration commits before apply, so a constraint
trigger it creates binds only the previously installed body (on a fresh
database it cannot bind a new managed function at all) until apply commits.
PostgreSQL cannot replace a constraint trigger, so whenever its source, kind or
rendered definition changes apply drops the trigger holding its name and
re-creates it after the routines, in the transaction that installs them; the
drop holds `ACCESS EXCLUSIVE` on the table until commit, so readers and writers
of that table wait and then see the new trigger with the new body. A kind change between
`ManagedObject::trigger` and `ManagedObject::constraint_trigger` needs no
retirement; `Retirement::constraint_trigger` drops only a live constraint
trigger, and `Retirement::trigger`, which earlier releases also let drop a
constraint trigger, now leaves one in place. Apply decides every trigger drop
from the trigger it reads under the table's `ACCESS EXCLUSIVE` lock, in a
transaction pinned to READ COMMITTED, so a trigger another session replaced
with the other kind is never dropped by a retirement, and a drop that reaches
a relation replaced under the same name fails the apply instead of standing.
Apply takes all its trigger-table locks first, each table and partition with
its own `LOCK TABLE ONLY`, and waits for one relation at a time while holding
none of the others, so routed writes and readers turning writers cannot
deadlock with it. Once it holds the set, it reads the partition trees again
and takes a new set if a partition was attached or removed meanwhile. When a
retirement's second catalog read finds trigger work outside the set, because
another session replaced a managed trigger meanwhile, apply fails with
`IdentityMismatch` instead of requesting more locks; run it again. Only a
foreign partition, which cannot be locked on its own, is locked later, by a
plain row trigger's statement on its partitioned table while apply holds the
rest. A session `lock_timeout` on the applying login bounds each wait. Every
lock needs `MAINTAIN`, `UPDATE`, `DELETE` or `TRUNCATE` on its relation,
partitions included, which `TRIGGER` alone, or owning only the partitioned
table, does not give. Without it apply fails with `42501` before changing
anything. An applying login that does not own every trigger table and
partition therefore needs the owners to grant it `MAINTAIN` on each of them,
including partitions added later. That grant belongs to the owners'
provisioning or migrations; Batter grants nothing. A drop waiting behind a
long transaction stalls the table's other readers and writers; Batter sets no
`lock_timeout`. Declare and retire a partitioned table's trigger on the
partitioned table, not on its partitions' clones, and retire a constraint
trigger renamed out of band under its new name. An adopted constraint trigger previously created by a migration is
re-created on the first apply that declares it. Every manifest requires a positive
`ManagedRevision`. Under the ledger lock, apply rejects lower revisions and an
equal revision with a different digest; verification checks the revision as well
as content. Existing five-column ledgers require a matching-content baseline
release before managed content can advance. Baseline adoption adds the sixth
column that older library builds reject. SQLx migrations precede this check and
may already have committed; this fence orders managed objects and the protected
application callback, not arbitrary migrations. See
[ADR-013](adr/013-managed-database-objects.md), the
[adapter README](../crates/batter-sqlx/README.md#managed-routines-and-triggers)
and the [lifecycle example](../examples/postgres-lifecycle/src/schema.rs).

### SQLx: durable reference path

For the durable reference path, application writes and Runledger submission must
use the same database transaction through Batter's opaque transaction capability.
Preserve upstream error distinctions,
especially outcomes around commit. A caller deadline or lost connection does not
prove rollback. Do not turn an ambiguous outcome into a generic "retryable"
Batter error. Implement application idempotency/reconciliation separately.

The reference service uses Runledger's READ COMMITTED `run_atomic` for
the command row, application delivery and Runledger enqueue. Scoped application
and domain operations preserve the transaction's birth identity. Exact
replay reads the committed command identity without enqueueing again; changed
input conflicts. The runner releases results only after commit/rollback acknowledgement. Interruption
before acknowledgement retires the connection and leaves uncertainty; no
asynchronous cleanup follows acknowledged completion. The operation boundary
retains known completion evidence before telemetry is finalized.
`GET /delivery-commands/{idempotency_key}` lets
the same authenticated owner reconcile without a response-generated identifier;
absence during settlement is not rollback evidence. The command performs no
automatic transaction replay. Its worker separately owns one selected provider
effect protocol; neither layer makes an exactly-once claim.

The provider row is inserted in that same transaction with a stable key derived
from the delivery UUID and a canonical versioned request containing owner, record,
generation and payload. The handler commits `reconcile_needed` before polling the
POST. A lost response, timeout, cancellation or worker death after that commit is
not retry permission: the next attempt performs keyed lookup first. Exact retained
acceptance confirms the original effect; retained-window absence permits the
original POST; mismatch or expiry becomes manual resolution. The local protocol
assumes 24-hour key retention. The application binds the SQL `resolve_before`
interval from `IDEMPOTENCY_RETENTION`; the database does not carry an independent
retention literal. Accepted retry delays have a separate
`MAX_ACCEPTED_RETRY_DELAY` policy, currently also 24 hours. Changing one policy
does not change the other. It proves no behavior for an arbitrary provider.

The handler first loads the retained effect state. Terminal states return without
provider admission; uncertain state reconciles before target-generation policy.
Only retained-window absence permits replay. Every effect mutation constrains its
legal source state in SQL, so local lifecycle events cannot downgrade uncertainty
or overwrite terminal truth.

Supported retained-data invariant failures and request-construction failures are
projected to `manual_resolution` under the same live native lease before the
handler returns a terminal failure. If that application update loses its lease,
the pinned Runledger completion predicates reject the stale handler outcome too.
This is application-owned failure projection, not a queue transaction or a claim
that arbitrary database tampering can be repaired.

Provider `Bulkhead` admission then waits inside the provider work phase that
`batter::runledger::PhasedJob` derives from the native invocation, using the
purpose-specific `BATTER_PROVIDER_CAPACITY`. Runledger has already
claimed the job and offers no attempt-neutral defer/refund, but its validated
global handler concurrency also bounds the number of provider waiters. This
durable-work composition avoids request-style immediate rejection without adding
a second claim engine or an unbounded waiter population. Admission interruption
records a source-state-specific outcome: pre-dispatch states remain known
undispatched, while `reconcile_needed` retains its acceptance possibility and
resolution deadline.

## Runledger: optional native lifecycle adapter

The five native Runledger packages are local workspace members under `runledger/`.
They share the facade's SQLx foundation without a root patch or sibling checkout.
The [compatibility manifest](reference-compatibility.md) records source provenance
and evidence limits. `batter-runledger` consumes inert `PreparedSupervisor`
values. Native supervision, durable policy, claims, observers, schedules,
workflows and retries remain owned by Runledger's distinct packages.

Protected startup passes its sealed registration target to
`batter_runledger::register_in`; the exact legacy `register(&mut Supervisor, ...)`
signature remains and shares the same implementation. The adapter translates local loop initialization, earliest stop time and complete
native settlement into Batter managed-component ownership. Native joins survive
direct waiter abortion. Reports retain later errors and unresolved descendants;
Batter skips dependent cleanup when settlement is unproved. Absolute phase
budgets exchange the earliest native/parent stop time, including tightening an
already-active wait. No application termination gate or independent join driver
is required. In-flight claims can still dispatch after stop; arbitrary detached
handler descendants and remote server sessions are not covered by native joins.

For work followed by finalization, register
`batter_runledger::PhasedJob::new(handler, reserve)?` with a `PhasedJobHandler`.
The native worker owns one adapter invocation. Work and finalization borrow the
same native execution services; finalization receives the complete work outcome
after work-future destruction and work-context cancellation. By default, both
phases must succeed before a native completion is accepted. An explicit
`settle_late` override may instead propose settlement of a successful value
returned after the shortened work deadline, without cancellation or panic.
Recovery requires successful finalization, clean future destruction and live
native invocation authority under the original deadline; ordinary finalization
cannot erase work failure. See the [invocation phase contract](guarantees.md#runledger-invocation-phases).
The required `failed` callback
receives both outcomes and returns only `JobFailure`, keeping retry policy with
the application. Native deadline, lease loss and task destruction still end
authority and can interrupt finalization. There is no independently spawned
coordinator or promise of finalization after invocation death.

`PhasedJob` privately derives `OperationPhases` from the native invocation.
The public `job_phases` function is removed; consumers cannot receive the pair.
Their root deadline is exactly `JobExecution::deadline()`, the instant the worker
enforces, on Tokio's view of the same monotonic clock; it is never rebuilt as
now plus the remaining budget. Work ends `reserve` earlier through
`reserve_finalization`'s checked arithmetic, finalization keeps the invocation
deadline. Construction rejects zero, oversized or unrepresentable reserves;
the current invocation must additionally have positive work time remaining.
Applications classify both phase outcomes, including construction/polling and
destruction panics, before choosing retry policy. The reference worker preserves
native non-retryable `Panicked` classification even if finalization also returns
a retryable error. A fence interruption reloads retained state under the live
lease during finalization; cancellation alone proves neither commit nor rollback.
Nested operation and outer phase interruptions share one exhaustive mapping
from application progress. Expiry after admission but before callback entry
remains an admission interruption; it cannot create dispatch uncertainty or
authorize a transition requiring a dispatch fence that was never written.
Runledger's `JobInvocation` ends when the invocation exits for any reason,
after the handler future is destroyed and before the outcome is persisted:
success, continuation, returned failure, panic, timeout, lease loss found by
progress or heartbeat, failed lease maintenance and task abort. Its exit hook
owns the root's only cancellation authority, so both phases and every derived
context are cancelled without a caller guard, forwarding task or paired call,
and no handler can cancel the invocation. A graceful stop that lets the
invocation finish does not cancel it. Custom `JobExecutionServices` without an
exit claim keep compiling but are refused with `JobPhasesRejection::Unsupported`;
derivation also rejects ended invocations and exhausted work before any
application work. The worker classifies a result or final-state write observed
at or after its deadline as `job.timeout_exceeded`; the positive reserve is
application policy. Notification does not join detached work, shield cleanup, undo remote
effects or authorize dependency cleanup, and applications keep their explicit
`OperationError`-to-`JobFailure` mapping; no generic conversion is provided,
because `JobFailure` keeps only kind, code and message and native policy treats
timeout and lease expiry as retryable.

The reference combines native initialization with fresh PostgreSQL health and
explicit application approval. The production registry contains the delivery
handler and grants ordinary approval after registration. Durable execution proof
belongs to isolated tests. Startup performs no control-job enqueue, advisory
lease, epoch allocation or reconciliation loop.

The separate offline retirement command disables the exact legacy native job
definition and cancels its remaining pending/leased global controls. It requires
external restart revocation plus verified identity and actual session/transaction
quiescence, including hidden sessions and prepared transactions. It refuses a
replacement mutating session and preserves history, migrations and sequence.
Native cancellation retains SQLx causes and secondary rollback failure. Optional
readback is a separate owned read-only command: it cannot rewrite a failed or
ambiguous primary result. Neither database snapshots nor an advisory lock prove
external restart revocation. See [retirement usage](../examples/reference-service/README.md).

Application writes and dependent job submission share a native transaction.
Rollback, idempotency and payload-conflict semantics belong to the selected
upstream protocol and application. External effects remain at least once unless
the external protocol independently protects them.

Copy correlation metadata into durable payload/envelope fields only through a
versioned, validated representation. Never persist a CancellationToken or Tokio
Instant, and never keep a job subordinate to an already-finished HTTP scope.
Each handler invocation derives its operation contexts from that invocation with
`batter_runledger::PhasedJob`: the worker's deadline and the invocation's exit
bound the job's work, not the enqueuing request. Retry policy stays native and
application-classified.

## Runlimit: optional protected native quota adapter

`batter-runlimit` consumes local native core, memory and PostgreSQL 0.4.0
from `runlimit/`, imported from master `12e035dac504a1d348c2058ee7ade8e61f2e7974`. There are no default features. `memory`
enables fixed-window/GCRA error bridges; `postgres` enables the native error
bridge and canonical outcome-aware attempt runner; `axum` selects HTTP assembly.
Policies, hashed subject keys, atomic batch validation, quota algorithms, storage,
transactions and migrations remain Runlimit's responsibilities. PostgreSQL
initialization and pools remain application/native-owned. Expiry maintenance is
not: `maintenance::register_in` is the canonical construction of a supervised
PostgreSQL limiter. It registers the native limiter's `cleanup_expired` as a
periodic component through the supplied registration authority and returns the
`MaintainedLimiter` that `Quota::new` and the HTTP assembly serve, so cleanup
cannot be omitted on that path. Each run deletes at most the configured nonzero
row bound on the limiter's own pool and login, within a budget derived from the
native acquisition and operation timeouts, and every failure stays recoverable.
The login needs its store's admission and expiry-cleanup `grants` selections;
choose `PeriodicStartup::after_first_success` to withhold readiness until one
cleanup has committed under it. A native `postgres` limiter used directly is the
unmaintained low-level form. See
[the maintained storage contract](guarantees.md#maintained-runlimit-postgresql-storage).
The reference service has not adopted this adapter. Explicit live attempt acceptance and its
limits are documented in the adapter README and testing guide.

`Quota::run(context, Checks::new(&checks)?, work_factory)` performs one native
`Limiter::check_all`. An empty protected batch is rejected before execution.
Constructing `Quota::run`'s future does not invoke the native limiter; a
never-polled operation cannot consume quota. At this pin, native `MemoryStore`
and `GcraStore` trait checks also defer evaluation until their futures are polled;
the focused Batter regression exercises both single and batch `MemoryStore`
checks. Once polled, the native check may take effect before yielding. Batter
does not expose the native future through its protected operation or infer
rollback from dropping an in-flight check.
Denial and backend failure never invoke the work factory. Allowed and shadow
decisions remain separate from the typed work result. `RunResult::Rejected`
contains the native denial, its batch index and the validated nonzero evaluated
batch size. `RunResult::Admitted` contains either an allowed batch of native
validated `Allowance` values, or a shadow denial with its native index, nonzero
batch size and quota details. Enforced members cannot occur in the allowed batch
type. Interruption
reports only `NotStarted` or `InFlight`; neither implies rollback. Admission and
work share
the parent's total deadline; cancellation after a grant can prevent work without
erasing the grant. No retry or refund is automatic. Inner work retries do not
repeat quota admission. A started check without an observed result means unknown
consumption, not proof of continued local execution or remote rollback.
The native check and the admitted work future are each heap-allocated once when
they start. A PostgreSQL limiter's acquisition and adapters nested in the work
therefore stay out of the caller's future size, layout and `Send` proof. The work
future must be `Send`; the internal HTTP boundary keeps its own direct path.

`HttpQuota::new(quota, policies, hasher, authenticate, subject)?.prepare(policy,
protected_routes)` derives each policy's key itself: the selector receives a
`SubjectDeriver` for that policy and returns `deriver.derive(material)`, rejects
an empty policy set or mixed enforced/shadow modes at construction, then owns
lifecycle/deadline -> async authentication -> native atomic batch ->
body/handler ordering. Subject-dependent native batch validation stays with
Runlimit. Every route passed to `prepare` is guarded. To expose a public probe,
call `.with_public_probes(PublicProbes::new().get("/live", handler)?)` before
`prepare`; the default has no unguarded handlers. A public GET probe that shares
a path with a protected GET route makes `prepare` panic during Axum route
assembly, before serving starts. Declare distinct GET paths. The supplied
protected `Router` is treated as a complete service: its custom root fallback,
nested fallbacks and method fallback pass the same admission, authentication and
quota gates as ordinary routes. An explicitly supplied protected root fallback
is retained; without one, unmatched paths receive the default unguarded 404. The
public builder accepts only literal GET paths (with Axum's implicit HEAD) and
returns a typed error for capture or wildcard patterns. It cannot accept a
Router or fallback. Unsupported methods on a declared probe path get Axum's
default 405 without an application fallback. Public probes bypass
lifecycle/deadline admission, authentication and quota; they receive no
protected `OperationContext`, but retain root observation and correlation.
Unavailable lifecycle admission therefore precedes a 401 only on protected
paths. The auth factory gets owned headers, direct transport peer and the
request context, not a body or untrusted principal extension. The subject
selector gets only the authenticated principal, direct peer and native policy.
It gets a `SubjectDeriver` for the policy, reads the policy from it, and returns
`deriver.derive(material)` for normalized subject material, never a key: only
`HttpQuota` creates a deriver, with the `KeyHasher` passed to `new`. Closure
signatures are checked at `new`. Handlers extract `Authenticated<P>`, whose
constructor is private; raw `Extension<P>` is never authentication evidence and
can be overwritten by unrelated middleware. No forwarded-header/proxy trust is
inferred. Behind a proxy, the direct peer is the proxy. Authorization remains
application policy; pre-authentication attempts use the separate `AttemptRunner`
described below.

One batch is intentional: stacked native single-check HTTP layers can charge an
earlier quota before a later denial. This adapter reuses native atomic checking,
not native single-policy HTTP layering. Shadow denial permits work. For an enforced native denial, `Retry-After` is present exactly when the
native `Denial` supplies a `Delay`. Its `seconds()` value is the native
whole-second result: zero stays `0`, and positive subsecond remainder rounds
up (for example, 1 ns to `1`, 2001 ms to `3`). Denials without a retry delay,
authentication failures and backend failures omit the header. Concrete
auth/backend errors stay internal as response `Arc<E>` extensions. Fixed
boundary rejections use exactly one JSON
`{"code": ...}` body and `Cache-Control: no-store`:

| Condition | Status | `code` |
| --- | --- | --- |
| Authentication failed | 401 | `authentication_required` |
| Native quota exhausted | 429 | `quota_exhausted` |
| Native storage capacity denied | 503 | `quota_storage_capacity` |
| Native backend failed | 503 | `quota_backend_failed` |
| Missing protected composition context, direct peer, or observer | 500 | `missing_context`, `missing_peer`, or `missing_observer` respectively |

The three 500 codes are defensive faults outside the supported opaque
`PreparedHttp` serving path. The pinned native `Denial` has exhaustive
quota-exhausted and storage-capacity reasons. A new reason requires an explicit
adapter mapping before a later Runlimit revision compiles. The generic
observation writer retains `other_denial` for manual assertions outside this
native adapter; this adapter does not emit it at the current pin.
The PostgreSQL bridge delegates certainty to native `BatchCheckError::consumption`:
commit-outcome-loss and commit-timeout are `PossiblyConsumed`; pre-commit failures
are `NotConsumed`. The native exhaustive errors no longer contain a
post-commit malformed-response variant. Native decisions are built before commit.
Nested quota check or work interruption is a lifecycle failure, not a fixed
quota rejection. `low_level::request_admission` captures the original request
metadata without any private request record that `InProcessClient::request`
lists, and installs an opaque interruption responder for the inner
adapter; it uses
the same `RequestPolicy` renderer as an outer cancellation or deadline. A
custom renderer, including `with_infrastructure_json`, owns that response's
status, safe body and headers. A completed native quota fact remains retained
when later work is interrupted.

`PreparedHttp::register_in` consumes the assembled service into native direct-peer
serving under process ownership. Its `in_process` alternative requires a synthetic
peer per request and cannot be served or converted into a Router or the Axum
adapter's `InProcessClient`. It dispatches through
`batter_axum::low_level::RouterClient`, the transport the adapter's
`InProcessClient` delegates to, so it accepts only an arrival-shaped request:
a request whose extensions carry an Axum routing record from an earlier
dispatch is refused whole at entry, before lifecycle admission,
authentication, the native quota check, a public probe or any handler runs,
with the sanitized `HttpFailure::Internal` response carrying
`InProcessRefusal`, one static ERROR event, no completion event and no
consumed quota. The marker is removed from every dispatched response.
Application extensions reach the assembly untouched, and the synthetic peer
still replaces any `ConnectInfo` the request carried. The check also detects
the adapter's own private request records: a map captured in a protected custom
fallback for an `OPTIONS *` request, with its `OriginalUri` removed by the
caller, is refused before authentication and with no quota consumed, because it
keeps the earlier observation and operational records. Probe routes
are explicitly unguarded. All routes, probes and fallback are covered by one root
observer with fresh server correlation. Opt-in
`low_level::operational_http_with_quota` retains
bounded quota facts across outer timeout or drop and publishes them into the
one outer observer in either supported operational-wrapper order. The adapter claims the sole
writer before protected handlers and discards it before public probe handlers;
ordinary operational HTTP allocates no
quota record. Its consuming start/finish API retains `NotChecked` before the
check, `Unresolved` after a dropped in-flight check, and a terminal native fact
after completion; a later work timeout has no writer to downgrade it. The
terminal value remains an adapter assertion, not a proof of native truth. Raw
subjects, credentials and error strings are not observations.
Body streaming and detached descendants remain outside response construction.

The independent `attempts::AttemptRunner` owns native reservation, bounded
verification, transaction-scoped receipt claim, final application decision,
native completion, and acknowledged commit. Credential verification occurs
outside the application transaction; final replay and account-status checks
occur inside it. `Authentication::Rejected` commits failure state and audit,
while infrastructure errors roll back. A stale claim prevents the application
callback. Construction requires `PgProfiledPool` with one authoritative schema;
native admission and completion share its immutable declared profile. The SQLx
foundation owns all pool normalization hooks, including release before fast-path
reuse. No arbitrary hook-bearing pool can construct the attempt owner.
`run_atomic_profiled_in` retains acknowledged and uncertain results before
operation resolution. A valid claim holds its native row lock through commit;
verification-lease expiry after claim does not revoke that transaction.
Native admission is heap-allocated once and completion uses the erased SQLx
runner, so the runner's future stays small inside handlers.

See the [compiled quota consumer](../crates/batter/examples/quota_service.rs),
[attempt consumer rustdoc](../crates/batter-runlimit/src/attempts.rs), and
[failure contracts](../crates/batter-runlimit/tests). Fourteen explicit PostgreSQL 18
attempt tests passed locally, including restricted-role/custom-schema admission
and completion, profile drift, and missing-authoritative-table rejection.
Fresh-agent usability evaluation remains unexecuted.

## postgres-test-harness: optional native fixtures

Reviewed baseline: postgres-test-harness 0.2.0 provisions/connects to PostgreSQL
18, caches fingerprinted templates, and clones isolated test databases. Its
public API is independent of SQLx. The reference probes select the exact Git
revision in the [manifest](reference-compatibility.md), with containers disabled.

`batter-sqlx` exposes `test_support` through its opt-in `test-support` feature.
`FixtureSuite` owns the configured harness and retains upstream template handles
inside one Tokio runtime; `DatabaseFixture` owns every declared native pool and
one disposable database lease. Reference tests enable this as a development
dependency and keep application SQL and migration execution local. The default
adapter graph excludes the harness. Generic `batter-test-support` stays a leaf.

`template_spec` frames ordered bundle identity, migration identity/type and exact
SQL bytes plus a setup revision using upstream `FingerprintBuilder`. Initializers
are trusted to match the inputs and close their pools before returning. No static
SQLx pool is shared across destroyed runtimes. Empty-database probes stay separate.

`ConnectionPlan` rejects empty, overflowing and over-budget declarations before
lease/pool acquisition. Pool maxima plus reserved standalone connections must fit
the selected per-database limit; per-lease admin observers count too. Suite
initializer/catalog pools are separately bounded in the consumer (normally one
connection each; the creation-cancellation observer uses two to hold and inspect
a catalog lock concurrently); upstream owner/template/lifecycle sessions are additional server usage.
Independent harnesses do not share a server-wide budget. The lock probe declares
three one-slot pools (operation, blocker, observer), acknowledges an advisory
lock, observes the exact `pg_blocking_pids` relation, then explicitly releases and
joins the transaction before independent readback and finish.

`FixtureSuite::start` owns native lease/template producers before their delivery
waiters can be cancelled. Producers publish acquired leases/templates into the
run registry before delivering access handles. After body exit the driver joins
all producers, closes each database's pools before consuming its lease, then
drains deferred cleanup. Cancelling acquisition, sibling failure and body panic
cannot move creation beyond that barrier. `FixtureReport` retains the body,
all acquisition outcomes, all database cleanup results and drain. Native producer
errors remain failures in the report even if the body handled their delivered
error. Template initializers are Send and static; their task panics become native
initializer errors so upstream awaits template abort. Initializer-owned pools and
operations still require explicit close/join before returning.

A run rejects allocation beyond its own simultaneous-lease capacity. Harness
clones share native admission: other owners must release leases for waiting
producers to progress. Cancelling observation does not cancel that wait or free
another owner's lease. Per-run cleanup does not shut down the server; the caller
retains server ownership and calls shutdown after all runs and leases finish.
Deferred drain is the upstream shared-queue barrier and can observe earlier
submissions from another owner; it is not an exclusive per-run queue.

`PoolAcquire(Arc<sqlx::Error>)` means registered pools await driver cleanup. Its
SQLx-typed cause also remains in `DatabaseCleanup::pool_failures` if handled by the body. Low-level `Connect`
means all opened pools were closed and lease cleanup was awaited; its absent
cleanup error means success. Both paths parse the lease URL once, construct and
retain every declared lazy pool, then check one connection per pool in
declaration order. After a failed check every declared pool, including pools
after the failing one, is closed before lease cleanup. SQLx maintains its
configured minimum in the background; an eager pool may connect as soon as it
exists. Only the owned `FixtureScope` path keeps every pool registered when its
acquisition waiter is cancelled; cancelling low-level `empty`/`from_template`
still drops the half-built fixture and can invoke destructive lease Drop. A lease URL selecting another database (for example through a `dbname`
query parameter) is refused with `LeaseDatabaseMismatch` inside
`sqlx::Error::Configuration` before any pool exists.

`ConnectionPlan::declare` collects `PlannedPool::lease_login` and
`PlannedPool::password_login` declarations, each returning a `PoolKey` that
selects its pool from the acquired database and never another plan's. A password
login takes a `SecretString` password and replaces only the username and
password of the lease's native connect options; it cannot select another server
or database and never reuses the owner's password. Role provisioning, grants
and `DROP ROLE` remain consumer or outer-server responsibilities, after the
report. Lease cleanup can terminate a lingering restricted session only when the
harness admin may signal it. PgProfiledPool-hosted fixture pools are unsupported;
apply session policy through native pool hooks.

Cancelling `FixtureRun::wait` leaves the same driver available to a later wait.
It returns a must-use borrowed report view; owned reports also warn on discard.
Joining the driver only establishes completion: callers inspect report outcomes
or consume `into_result` to decide fixture success.
Dropping its handle detaches the driver and loses report observation. Callers
must join operations and release checkouts before returning; a held checkout can
keep cleanup pending. Runtime destruction and internal driver failure have no
completion guarantee. The low-level `DatabaseFixture::finish` remains available
for caller-managed sequencing; cancelling that future or dropping that owner can
invoke destructive upstream lease Drop. `batter-kjl` tests both live-driver waiter loss and actual runtime loss: the
latter can queue deletion through native lease Drop while a checkout is held.

Use native SQLx pools and application migration entrypoints. Close all application
connections before returning a database lease. SQLx 0.9 pool close returns unit;
its incomplete observation must be distinguished from a returned cleanup error.
Preserve body failures and the actual lease/deferred-drain failures on their
respective paths; a first question-mark must not skip independent cleanup.

The inspected harness queues cleanup on lease Drop. Keep the lease in an
explicitly driven owner while connection shutdown remains incomplete; dropping
a skipped finalizer or calling defer is not non-destructive retention. External
harness shutdown is a no-op, so deferred cleanup requires a separate awaited
drain. If an adapter detaches SQLx connections, pool close alone cannot prove
those sessions stopped; fixture release needs their separately observed
termination. No runtime-death or arbitrary async-drop guarantee follows. Keep
a separate empty-database path for migration-order tests.

Do not issue Docker CLI cleanup, clone databases manually, delete by name prefix,
reset dirty test databases for reuse, or advance PostgreSQL clocks by calling
Tokio's time::advance. Do not silently pass tests when the database is unavailable.
Use explicitly selected live test targets and report prerequisites or failures.
The workspace checks enable all features and targets: feature gating alone
cannot keep database-dependent cases out of ordinary verification. The reference
compiles ignored live cases during those checks and runs them through an
explicit prerequisite-checking runner; skipped cases are not executed evidence.

## OpenTelemetry metrics export: protected adapter

The facade's optional `otlp` feature exposes `batter::otlp`; direct consumers use
`batter-otlp`. Both depend on core, with no exporter in the default graph.
Applications prepare an explicit endpoint, bounded service identity and validated
`Schedule`, then pass that inert owner with a protected `ScopedStartup` to
`batter::service::start`. There is no canonical arbitrary-future runner or
separate install/flush/close sequence. Environment names, deployment policy and
exit classification remain application-owned. The reference service retains its
`metrics-export` feature and literal-loopback HTTP policy.

Core synchronously installs diagnostics and selected Unix signal listeners before
returning the sole service owner. It owns protected initialization, startup failure
cleanup and checked running shutdown, then releases an opaque diagnostic completion
observation. The service result lives independently of the diagnostic task, so
installation, periodic or finalization panics cannot replace it. Owner drop requests
drain; cancelling a borrowed waiter requests nothing. Observers retain completion
without retaining service ownership. The public `Diagnostics` trait is a lower-level
adapter extension seam with explicit install/order/bounding obligations.

The adapter uses `metrics-exporter-otel` 0.3.1, OpenTelemetry/SDK 0.31.0 and OTLP
0.31.1. Native aggregation and protobuf encoding remain upstream; the experimental
custom-reader interface is private. Core owns metric definitions and label validation;
the adapter bounds complete keys before delegation, exports cumulative snapshots with
one serial owner and retains typed transport/partial-rejection outcomes. Requests
are capped at 2 MiB, responses at 64 KiB, with no queue or retry. Missed ticks
coalesce in constant time. `ManualReader::force_flush` is not network delivery.

Final export begins after retained service completion and any in-flight periodic
attempt, with a separate allowance. Normal finalization closes resources once.
Guard closure waits for in-flight recorder delegation, then rejects later
registrations and descriptions before they reach the bridge. Handles already
obtained by detached producers cannot be revoked or joined by the guard.
The final report reads rejection counts after this closure barrier.
Allowances bound yielding I/O, not synchronous SDK collection/closure; panic cannot
prove resource closure. Coverage describes reports, including missing reports,
unjoined work and skipped cleanup, not global quiescence. Installation remains
process-global and cannot be reset; rejection closes only the rejected pipeline.
The Batter-only guard intentionally excludes application metrics.

Native builders still read ambient configuration, so preparation rejects `OTEL_*`
and uses explicit empty resources. Applications must not mutate environment during
preparation. See the [adapter guide](../crates/batter-otlp/README.md),
[reference configuration](../examples/reference-service/README.md#opt-in-metrics-export)
and [primary sources](references/runtime.md#reference-metrics-export-reviewed-2026-09-26).

## Outbound provider exchange: experimental transport evidence

`Origin::public_https` retains a public-address policy on the origin and filters
DNS candidates before the existing bounded dialer; no preflight/re-resolution
gap exists. Ordinary `Origin::https` still supports private services. See the
[public-destination contract](../crates/batter-outbound-http/README.md#public-destinations).

The experimental `batter-outbound-http` package (`batter-3s1a`) owns one question
about an outbound HTTP request: could this attempt have reached the peer?
[ADR-015](adr/015-outbound-transport-evidence.md) records the decision. It is
not a provider adapter: ADR-014's rejection of provider adapters and of a
generic provider interface stands, because provider failure contracts differ,
and the shared part is only the transport rule that every surveyed application
root hand-wrote. The contract is in [guarantees](guarantees.md#outbound-provider-exchange)
and the upstream evidence in [references](references.md#owned-outbound-http1-connections-2026-11-04).

Call the exchange in the crate or module that owns the provider protocol: the
code that already defines the provider's requests, reads its statuses and bodies,
and owns its idempotency keys or dispatch fence and its reconciliation. Build
one `Client` per provider origin where that code is constructed and clone it to
share TLS configuration, and take each request's deadline only after preparing it. Pass
a path as separate segments, such as `["v1", "effects"]`. `["v1/effects"]` is
one segment, sent as `/v1%2Feffects`. HTTP handlers, job handlers and commands
call that provider code, not the exchange directly. Do not wrap the exchange in
a cross-provider trait, a second client builder or a status-classifying helper. A hand-built reqwest
client bypasses the fixed profile; an adopting application that wants every
provider send to go through the exchange needs its own lint against direct
reqwest sends, which this repository does not supply.

Map each outcome to an application decision:

- Only an outcome for which `proves_unsent()` holds, `NotStarted` or
  `NotDispatched`, may release a dispatch fence, refund a reservation or quota
  grant, or justify sending a non-idempotent request again without
  reconciliation. It covers this attempt only; whether an earlier attempt of the
  same operation was sent stays application evidence. Only the package can
  produce these two outcomes.
  - Send again only after a `NotDispatched`, with a backoff and a fresh budget
    check.
  - A `NotStarted` stands for the deadline or context it was given and returns
    without yielding. Sending again under the same budget returns it at once,
    so a loop that resends after every `proves_unsent()` outcome spins without
    yielding.
- `Unknown` keeps the fence and the reconciliation path, because the provider
  may have acted. The request may also still reach the peer after `Unknown` is
  returned, so reconciliation must tolerate a late arrival. A dropped send
  future counts as `Unknown`. Never replay a non-idempotent request
  automatically from `Unknown`: RFC 9110 §9.2.2 permits that only with a means
  to know the request is idempotent or to detect that it was never applied.
- `Responded` needs provider-specific interpretation, checked against the
  provider's primary documentation, before it means accepted, refused or
  retryable. The status can come from an intermediary such as a load balancer,
  a 3xx is returned rather than followed, and `Body::TooLarge` and `Body::Failed`
  keep the status while the provider's result may be in the unread body. A body
  with neither `Content-Length` nor chunked framing ends when the peer closes
  the connection, so a `Body::Complete` of that kind cannot show that nothing
  was cut off.
- The package zeroes the response-body storage it owns before releasing it, and
  the guarantee ends there. For a sensitive body, keep `Bytes` handles instead
  of copying: `to_vec`, `Vec::from(bytes)`, `BytesMut::from(bytes)` and parsed
  values are the application's to wipe, and a returned body is never uniquely
  owned, so those conversions always copy. See the
  [contract](guarantees.md#outbound-provider-exchange).

The facade's [`outbound_exchange` example](../crates/batter/examples/outbound_exchange.rs)
is the consumer contract:

- it writes the in-flight fence in a work-phase step (`example.fence`) before
  `send_in`;
- the exchange runs in the work phase of `reserve_finalization`;
- one exhaustive `match` with no wildcard arm settles the application's fence;
- the outcome is recorded in the finalization phase. A cancelled parent
  cancels finalization too, so nothing is recorded and the fence written
  before the send stays held.

Its [tests](../crates/batter/examples/outbound_exchange/tests.rs) check these
cases:

- a delivered receipt settles the fence after one request;
- a receipt status whose body exceeds the limit keeps the fence held;
- a refused connection releases it;
- a work phase too short to attempt is refused unsent and still recorded;
- parent cancellation in flight holds the fence and records nothing;
- only the outcomes for which `proves_unsent()` holds release it.

Await `send_in` directly in the context that bounds it. Wrapped in `run`,
`retry`, `timeout` or `select!`, the exchange is dropped when the outer
interruption wins and returns no outcome. `run`, and `retry`'s attempt boundary,
also discard an exchange that completes in the same poll as a cancellation.
Because the exchange returns `RESERVE` before its context's deadline, a wrapping
`run` on the same context normally sees it complete first (unverified).

- A wrapper cannot map a lost exchange to `NotStarted` or `NotDispatched`,
  which have no public constructor; it can build `Exchange::Unknown`.
- No test exercises a dropped or wrapped exchange.
- `RESERVE` only lets the classification arrive before the deadline. It is not
  a recording budget, so reserve finalization time for the record.

Batter's `retry` remains the in-process replay owner, with the caller's
`ReplaySafety` assertion and classifier:

- derive the idempotency key and payload once, outside the attempt factory;
- prepare a fresh request from them inside each factory, since
  `PreparedRequest` is not `Clone`;
- pass the attempt's context to `send_in`, so that the reserve and start gate
  sit inside the attempt cap;
- classify the provider crate's own error rather than an `Exchange`.

`ReplaySafety` has no value for a non-idempotent request that may be sent again
only after an attempt proved unsent. `Idempotent` and `Deduplicated` would
overclaim, and `Never` stops after the first failure. Such a request needs a
hand-written second preparation after a `NotDispatched`, or a durable job.
Durable retries keep Runledger's policy; a handler passes a context derived
from `batter_runledger::JobWork` to `send_in`. Neither the retry nor the
Runledger composition is exercised by a test in this repository.

With default features, `batter-outbound-http` has no Batter runtime dependency, so a
provider crate that must stay free of `batter-core` calls
`send(deadline, limit)` with a `tokio::time::Instant`. Its only cancellation is
dropping the future, which produces no outcome and counts as `Unknown`; the
application root passes `context.deadline()` from its own `OperationContext`.
Either path must run inside a Tokio runtime with its time driver enabled.
An application on the facade selects feature `outbound-http`, which enables
`operation`, and calls `send_in(&context, limit)`: a cancelled context returns
`NotStarted(Cancelled)` before handoff, including during connection setup;
after handoff cancellation returns `Unknown(Cancelled)` or `Body::Failed(Cancelled)`. Both paths return one type:
the facade feature runner compiles the facade's `Exchange`, `PreparedRequest`
and `http::StatusCode` as the direct package's, compiles `send_in` with the
`outbound-http` feature alone, and requires `batter::outbound_http` to be absent without
it. A crate whose policy forbids every Batter-named dependency, as Consumer B's
provider crates do, can adopt neither path; the survey counts it as evidence of
need, not as an adopter.

`Client::new(origin, connect_timeout)` is the only constructor. A client fixes
one validated origin and shares only its TLS configuration when cloned. Every
exchange opens a fresh TCP connection, performs TLS for HTTPS, and uses hyper's
low-level HTTP/1 connection API. The exchange future drives that connection
itself; it never spawns a connection driver or writer. There is no pool,
connection reuse, resend, redirect, proxy lookup or content decoder. Every call
therefore pays connection and TLS setup. Feature unification with another
client's HTTP/2 or gzip support cannot change this transport.

TLS keeps the explicit *ring* provider, TLS 1.3 and 1.2 only, ALPN `http/1.1`,
and the operating system verifier for HTTPS. Loopback HTTP clients use an empty
root store and never read the host certificate store. On Linux, HTTPS client
construction loads the host store (`SSL_CERT_FILE`/`SSL_CERT_DIR`); an empty
store returns `ClientError::Build`. On macOS, the platform verifier runs during
the handshake. No process-default provider is installed or needed here. Other
crates using default-provider rustls builders still need application-owned
configuration when their graph enables both providers.

The normal transport directly requires hyper `^1.11.1` (client/http1),
hyper-util `^0.1.20` (Tokio I/O adapter only), tokio-rustls `^0.26.4`
(resolved 0.26.6), rustls `^0.23.46`, rustls-platform-verifier `^0.7.1`,
http-body-util, Tokio, url, http and bytes. reqwest is dev-only for the proxy
control and feature-unification tests. Fault tests remain ordinary regression
checks on dependency upgrades; unsent classification no longer relies on
undocumented hyper-util error kinds or the exact locked client implementation.
The facade graph check rejects reqwest and hyper-util's legacy client in the
shipped example. Low-level HTTP/1 has no redirect, retry or pool resend owner.

Hostname address fallback stays inside the exchange future: it runs at most
two TCP candidates under the same setup deadline and drops losers before TLS
or HTTP handoff. A slow first address cannot consume every later address's
opportunity. The request assembler retains the previous default `Accept: */*`
only when the caller supplied no Accept; provider-specific values remain the
provider module's choice.

No consumer `poll_before` wrapper is needed to prevent late handoff or late
writer resumption. An outer timeout may still cap the whole operation, but it
can discard an exchange and therefore cannot produce unsent proof. Bytes the
kernel accepted before interruption can still arrive later; reconciliation
retains that remote uncertainty. See the phase and write gates in
[guarantees](guarantees.md#outbound-provider-exchange).

This is a focused experimental extraction, ADR-014's first track. The bundle is
justified by coupling: `NotDispatched` is sound only while the same library owns
redirects and retries, and the body cap must sit inside the head's deadline.
Stable promotion follows the [extraction criteria](#dependency-direction-and-extraction-criteria)
unchanged: two different application composition roots adopting it, exercised
partial-startup and shutdown failures and this documented version contract.
Until then the package stays experimental, and because its outcome enums are
exhaustive, every new variant is a hard cut with a `Breaking:` entry. No
surveyed root uses it yet; the realistic first adopters are Consumer A's direct
client and Consumer C's clients. Facade examples and the reference service are
not adopters.

## Dependency direction and extraction criteria

Applications depend on Batter and the upstream libraries. Batter adapters may
depend on upstream libraries; upstream core crates must not depend on Batter.
Select adapter packages explicitly rather than requiring all integrations for
every consumer. Keep application-specific composition local until shared
operational invariants justify an adapter. The user-approved Runlimit prototype
established a direct library path without requiring a reference-service task
first; it does not establish application adoption or stable API maturity. Integration fixtures may
depend on the participating libraries; the foundation must not depend back on
them through its generic test utilities.

Before promoting an adapter into a stable public API, use it in two different
application composition roots, exercise partial-startup and shutdown failures,
and document the external version contract. An ergonomic convenience is not a
reason to hide native SQLx transactions or collapse meaningful upstream errors.
[ADR-014](adr/014-reuse-after-two-consumers.md) records which adapters the
surveyed application roots use, and keeps promotion a per-adapter decision.


### Optional fixture session observation

Install `FixtureSuite::with_session_observer` before `start`. The shared
`SessionObserver` takes a caller-budgeted admin pool on the same server, outside
the disposable databases, and a positive attempt deadline. After tracked pools
close, it requires database presence and absence of all database sessions,
including detached ones. Applications must stop new connection producers first;
this read does not fence a later connection. The minimal reference fixture uses
two separately bounded one-slot admin pools: session observation and independent
body/catalog diagnostics. Initializer pools remain caller-owned.

A timeout or native observation failure retains the lease and appears in
`cleanup_progress`; independent databases keep cleaning. Repair the cause and
call `SessionObserver::retry_with` to resume parked observations, including with a
replacement admin pool. Failed attempts remain in `observation_failures` after
recovery. `FixtureRun::wait_for` returns `Ok(None)` for pending observation; only
`wait`/`into_report` yields a completed report. Neither pending nor driver join
means clean reuse. Losing the retry control can strand the live driver; destroying
its runtime can run destructive native lease Drop. No native close error is
invented for SQLx's unit-returning `Pool::close`.

Retry replacement does not close the old pool's sessions. The shared completion
owner exposes retained native pools through `observer_pools()` for explicit repair.
If one accidentally connects inside a disposable database, close it and witness
backend exit before requesting the corrected retry. The wrong-target regression
recovers the same pending owner without keeping an external wrong-pool clone.
Automatically closing replaced pools would disrupt
active attempts or other runs sharing those pools.

The unpublished fixture API now shares PoolAcquire's payload through Arc and adds
per-database pool/observation failure collections. Workspace consumers and struct
literals move together; downstream source consumers must adapt payload matching
to `as_ref()` and inspect the new collections. Domain/native causes retain their
concrete identity. Generic `Script` and `finish` remain unchanged leaf helpers.

The reference consumers share `ObservedRun::finish` with a 30-second whole-run
wait budget. Pending returns a redacted phase/count error owning the original
`FixtureRun`, retry control, all session pools and the diagnostic pool. Downcasting its concrete cause
permits repair and another bounded finish; no retry is automatic. The private retry method retains each replacement pool with its control;
completed runs close all session pools. The caller must retain a diagnostic clone;
after a successful driver join, that clone stays open for caller-owned catalog
checks and awaited closure. A terminal
driver JoinError instead closes diagnostics in the completion helper before
propagation. The same wait budget covers these administrative closes; a blocked
close retains the cached report/JoinError and pools in the pending owner. Discarding a pending error loses observation
and recovery control while the live driver continues; destroying its runtime
can still invoke destructive native lease Drop. This is a consumer test-failure
policy, not a cleanup-completion or async-drop guarantee.

Retry requests broadcast across all databases/runs using the same SessionObserver.
Unread requests coalesce. A request during an active attempt does not cancel it;
if that attempt fails, the unread request authorizes the next attempt immediately.
A successful attempt needs no retry. The first attempt uses the latest pool.
The budget covers connection acquisition and every catalog poll: timeout means
absence was not established, not proof that sessions were present.

The reference test boundary (`assert_probe`) panics on an unrecovered pending
error. Its per-test runtime can then be destroyed and native lease Drop can
submit FORCE deletion; a bounded failed test is not a retained-runtime cleanup
guarantee. Callers needing recovery must keep the runtime and the typed pending
owner alive. A missing database remains ObservationTarget/pending. This catches
the wrong-server test's missing name, but an identical name on a different cluster
could pass; the caller must select the actual harness server. No API treats
external deletion as successful owned cleanup. The native pg_stat_activity catalog
and its normal session-identity visibility are required; a substituted filtered
view is outside the contract. Session absence does not inspect prepared transactions,
active logical replication slots or subscriptions. Those can still prevent native
DROP and appear as consuming-cleanup errors.

The reference suite exercises the missing-target branch against a distinct
PostgreSQL cluster, restricted-login visibility, cross-run retry and pool closure,
pre-first-attempt replacement, template recovery and both Tokio runtime flavors.
Its SCRAM startup negative control establishes a narrower boundary: a backend
can exist with no assigned database name, allowing observation to advance to
native lease cleanup while that connection is still starting. PostgreSQL 18's
subsequent DROP may wait on its process-signal barrier. The test closes the
startup connection and awaits the same driver before claiming completion.
A separate real autovacuum worker keeps observation pending until that worker
exits and the caller explicitly retries. Stop connection producers, including
startup attempts, before body exit; native cleanup phases are not completed reports.

`DatabaseProgress` Debug follows report privacy: only phase and failure count are
formatted; names and native causes remain available for deliberate typed inspection.
The detached-session probe transfers its session pool to the completion owner and
has no outer close on a pending result. Its two-second attempt gives backend exit
more margin; the five-second witness deadline remains independent.

Parked leases also retain upstream admission permits. A shared harness whose
capacity is exhausted by pending observations cannot admit further leases until
recovery releases capacity; observe and repair existing runs before awaiting new
ones. A shared retry control does not create additional capacity. Pending
reference summaries distinguish `driver_joined=false` from admin closure after
a joined driver, and separately report `driver_failed` without native contents.

Reference completion starts all retained observer-pool closes concurrently. An
older pool's held checkout cannot postpone marking later replacements closed.
The pending owner still retains every pool and the cached driver outcome until
explicit recovery; the timeout grants no remote-cleanup or async-drop guarantee.

## Application settings constructor handoff

The foundation's `settings` module has no SQLx, Axum or Runledger dependency.
The runnable HTTP example uses its literal source reader and bounds, retains
`BulkheadCapacity` and `ResponseConstructionBudget`, and passes those witnesses
into the actual router. The reference package owns concrete
`config::{ServingSettings, MaintenanceSettings, PreparedServing, PreparedHttp,
PreparedMaintenance, PoolSettings, WorkerSettings}`. Serving construction retains
Batter `BulkheadCapacity`/`ProcessCapacity`, Axum `ResponseConstructionBudget`, a
password-qualified endpoint, a concrete authenticator, and a validated native
`JobsConfig`, a validated provider origin and a redacted provider credential.
HTTPS is required except for loopback HTTP fixtures; redirects are disabled.
Maintenance recognizes only its database schema and has no
promotion or conversion into the serving types.

Use `ServingSettings::from_process(selected_path, overrides)` once, then transfer
the result through `runtime::prepare` before acquisition. The returned must-use,
non-cloneable `PreparedServing` owns inert `PgPoolOptions`, `PgConnectOptions`,
`Supervisor`, `JobsConfig`, provider client/bulkhead, bind address, `PreparedHttp`
and any prepared metrics pipeline; `runtime::run` and `runtime::start` accept only
that owner and return or publish a retained `ServiceCompletion`. Router construction consumes only `PreparedHttp` and is
infallible because authentication and local operational values are already
concrete. Offline commands separately consume `MaintenanceSettings::prepare`.
Tests can inject file/environment/override sources directly.
Precedence is defaults < explicit file < captured environment < explicit
in-memory overrides. Dedicated files/overrides reject every unknown key;
environment ignores unrelated names but rejects unknown BATTER_/JOBS_ names and
all PG* entries. Maintenance additionally ignores known serving-only names from
captured environment without parsing them; its dedicated file and overrides
remain database-only. Native preparation also rejects actual PG* entries even when a
settings loader was injected. Keep process environment unchanged during native
construction; no passfile, native URL fallback or `JobsConfig::from_env` path is
used. The application owns command schemas and password/TLS policy; Batter owns
the reusable operational witnesses rather than a generic configuration mode or
typestate framework. See the
[reference settings schema](../examples/reference-service/README.md).

The reference fixture paths and delivery command root consume these outputs.
The command root uses configured authentication, request deadline, pool,
Bulkhead and finite-process constructors; live held-work cases prove their
runtime effects. Its worker transfers native preparation to `batter-runledger`,
preserving native intent-promoter inheritance. Each enabled loop acknowledges
local initialization; fresh health and application approval remain separate.
The production registry installs `records.delivery.execute`; ordinary readiness
approval follows that registration, independently of native acknowledgement and
fresh health.
Authorized external migration remains `batter-7r3.6`.
The producer does not introduce Runlimit settings or an alternate job supervisor.

Acquire inside existing `Startup`, reserving cleanup before acquisition and
registering immediately after success. Pool close returns unit; retain native
acquisition/initialization errors and every cleanup record without inventing a
SQLx close error. Keep the external fixture lease owned until pool finalization
has completed, then await lease cleanup and deferred drain. The new live startup
probe follows this order; offline file-resource tests retain a real acquisition
error alongside a separate real cleanup failure.

The adapter requests native shutdown at Batter drain and exchanges the earliest
stop time. Native settlement retains all tracked joins outside the direct waiter;
Batter owns the conservative dependent-cleanup decision. Application code does
not add nested cleanup drivers or infer stopped descendants from wrapper exit.

Live reference preflight and fixture acquisition share the application validator
through a private live-endpoint policy. Preflight authenticates with the same
explicit SQLx options as the configured startup probe. Both endpoint settings
validate before either connection opens; the native checks retain primary
superuser/autovacuum/track_counts requirements and reject equal signed cluster
identities. Each read-only pool closes before its result is interpreted. The
entrypoint returns only a fixed success marker or sanitized error. The validated URL
handed to the harness encodes query `+` as `%20`, so the harness's native
tokio-postgres parser receives the same spaces as maintenance preparation and SQLx. It also
serializes the validated hostname and database, canonicalizes the disabled TLS
mode and retains an explicit empty password instead of permitting SQLx passfile
fallback. IPv6 literals are rejected at this private live boundary: the locked
SQLx URL parser retains brackets during TCP lookup. Use `localhost` or
`127.0.0.1`; direct application construction still supports native IPv6 options. Userinfo
`+` and existing percent escapes retain their meaning. The Python runner
owns budgets and exact case inventory, not endpoint parsing or credential
fallback. Ordinary native-constructor tests cross a cleared-environment child
boundary, and the matrix requires success with hostile PG* parent variables.
The acquisition, cleanup-failure, pool-failure and primary/secondary observation
fixture roots all consume the shared handoff; their custom budgets do not re-read
the original URL.

### PostgreSQL verifier identity and evaluation limits

The SQLx verifier preserves discovered identities separately from their effective
permission sources; cross-schema multiranges remain covered. Qualified finding
names use individually quoted components and canonical routine signatures.
Captured evaluation cooperates with the existing OperationContext and fails
with EvaluationCapacity instead of returning partial results when work or report
limits are exceeded. The canonical pool/context entrypoints and client retirement
remain unchanged. See the adapter README for exact policy, row, work and payload
limits and the expected native idle-rollback warning.

Verifier scope is an explicit PostgreSQL18 capability contract. Selected temporary
namespaces and dependencies yield Incomplete/TemporaryNamespaces through every
entrypoint. Consumers should declare supported persistent objects and handle
unsupported results; they should not recreate missing namespace rules. PUBLIC
relation declarations replace column defaults unless a column is explicitly
declared, matching required-policy validation. The adapter preserves snapshot
evaluation because native privilege inquiry caches may observe newer grants.

Migration verification supports standalone ordinary ledgers. Inheritance in the
captured snapshot returns Incomplete/InheritedMigrationLedgers; ONLY reads prevent
late attachment from changing the snapshot relation set. Consumers retain native
migration policy and must not treat an unsupported ledger as verified.

When a manifest declares column authority, also declare its parent relation even
when no relation-level privilege is allowed. This makes the relation's ownership,
row-type and PUBLIC settings explicit and is enforced by compilation. Grant-plan
rendering rejects PostgreSQL's PUBLIC/NONE spellings and reserved `pg_` role
namespace, but applications still own membership and selection for ordinary role
targets.


## Owned native database composition

Use `PgLease::migrate` for application-selected SQLx migrations, or
`PgLease::migrate_and_apply` when the application also declares managed
routines and triggers. For Runledger,
construct `RunledgerDatabase` with an explicit `PgSessionProfile`, then use
`verify_schema(&database)` and `run_atomic(&database, async |scope| ...)`.
The database owns mandatory acquisition hooks for role/schema/timeout/tenant
policy; workers and ordinary operations use `database.pool()`. Atomic and snapshot
reset re-establish the same policy before exposing SQL. Required intent recording
rejects known conflicts inside the transaction, before application state commits.
Intent recording precedes the consuming `scope.queue()` transition; enqueue is
available only in the resulting queue phase. No
native resource view or compatibility module remains. Dependency direction is
`batter-runledger -> runledger-postgres -> batter-sqlx -> batter-core`.
The facade optionally selects the integration; SQLx alone never selects Runledger.

`NativeReport` now owns Runledger's consuming settlement classification. Borrow
`native()` for diagnostics or `settlement()` for the typed outcome. The managed
adapter derives success and cleanup eligibility from those unforgeable variants,
not caller-supplied flags. Explicit `CommitUnconfirmed` remains an unknown native
effect; reference retirement preserves it and never automatically replays it.

## Restricted intent reconciliation

Use `batter::runledger::run_atomic` and the scope's
`reconcile_job_enqueue_intent(JobScope, intent_id)` for retained intent recovery.
Both intent and queue phases, including policy scopes, expose this read without
reopening intent recording. Match `IntentReconciliation` and then
`IntentCorrelationState`; promoted state carries `CorrelatedJob`, and current
`CorrelatedDefinition` is optional. Add the native grant selection
`RunledgerOperation::IntentReconciliation` to the application's exact-role
manifest. It is metadata-only, but does not authorize a tenant or revoke earlier
grants. See the [migration](../runledger/CHANGELOG.md) and
[evidence](evidence/intent-reconciliation-2026-11-05.md).
