# References: Inbound HTTP, browser policy and serving

[Reference index](../references.md) · [Documentation index](../README.md)

These source checks support current contracts. Each record names the
version and date actually inspected; it is not a new dependency audit.
Re-check the resolved dependency before changing an integration.

## Owned frame hand-over, checked 2026-12-01

Checked the resolved registry sources for `batter-9wig.17` and `batter-9wig.18`:

- In bytes 1.12.1, `Bytes::is_unique` reports whether converting to mutable
  storage can reuse the allocation. It always reports false for custom owners.
  [Bytes::is_unique](https://docs.rs/bytes/1.12.1/bytes/struct.Bytes.html#method.is_unique).
- In http 1.5.0, `HeaderValue::from_bytes` validates the slice and copies it
  into independent storage. The adapter restores the sensitivity flag on the copy.
  [HeaderValue source](https://docs.rs/http/1.5.0/src/http/header/value.rs.html).
- In tracing-core 0.1.36, dispatching an event can borrow the thread-local
  default dispatcher through the subscriber callback. Installing a dispatcher
  inside that callback attempts a mutable borrow of the same cell.
  [Dispatcher source](https://docs.rs/tracing-core/0.1.36/src/tracing_core/dispatcher.rs.html).

## HTTP/1.1 transport ownership, reviewed 2026-09-10

The follow-up harness review checked the [Cargo environment reference](https://doc.rust-lang.org/cargo/reference/environment-variables.html)
and [Rust module reference](https://doc.rust-lang.org/reference/items/modules.html).
`CARGO_MANIFEST_DIR` identifies the consuming package, not the source file's
original package. Source inclusion also compiles nested test modules in that
consumer. Therefore generic process mechanics now live in workspace-private
`test-support/process/`, with fixture assets, scenario policy and self-tests
attached only by their owning foundation suite.

For `batter-u0m`, rechecked Cargo.lock and the downloaded primary Cargo registry
sources: Axum **0.8.9**, Hyper **1.11.1**, hyper-util **0.1.20**, Tokio **1.53.1**,
and http-body **1.1.0**. The test adds a direct development dependency on the
already resolved http-body and enables Tokio io-util; no versions changed.
The browser could not retrieve the pinned docs.rs pages; source inspection used
the exact locally resolved registry packages, not a different online version.

- [Axum serving source](https://docs.rs/axum/0.8.9/src/axum/serve/mod.rs.html):
  `WithGracefulShutdown::run` spawns the graceful-signal future, spawns each
  connection in `handle_connection`, stops accepting on the signal and waits on
  `close_tx.closed()`. Each connection owns a receiver until its future ends.
  The serving wrapper does not retain connection JoinHandles. Aborting it drops
  its wait; it does not join connections. `IntoFuture` returns Ok after run;
  connection errors are observed separately inside the spawned connection task.
- [Hyper HTTP/1 builder](https://docs.rs/hyper/1.11.1/hyper/server/conn/http1/struct.Builder.html):
  the inspected builder defaults keep-alive to true and half-close support to
  false. `half_close(true)` would permit continued response work after a read
  EOF during a request. The fixture uses Axum's default transport and explicitly
  closes both client socket directions; it makes no write-half-only claim.
- [http-body contract](https://docs.rs/http-body/1.1.0/http_body/trait.Body.html):
  body frame polling is separate from constructing a Response. The controlled
  test body acknowledges a pending poll, releases data explicitly, records None
  and records destruction. Native client framing and EOF are checked separately.

These implementation facts motivate the tests; only the executed loopback
evidence establishes the observed behavior in [ADR-008](../adr/008-http-transport-ownership.md).

## HTTP/1.1 lifetimes, reviewed 2026-09-10

For `batter-u0m`, rechecked the actual Cargo.lock and locally cached upstream
registry source: **Axum 0.8.9**, **Hyper 1.11.1**, **hyper-util 0.1.20** and
**Tokio 1.53.1**. Versioned docs.rs retrieval failed in this session; these
semantics were verified directly in the exact resolved upstream source rather
than inferred from another version's documentation.

- [Axum serving source](https://docs.rs/axum/0.8.9/src/axum/serve/mod.rs.html):
  `WithGracefulShutdown::run` spawns the signal task, stops accepting after the
  signal, drops its listener, and awaits `close_tx.closed()`. `handle_connection`
  spawns native connection tasks, passes graceful shutdown to their futures and
  drops a completion receiver after they finish. Connection errors do not become
  the outer serving result. Aborting the wrapper is not a join of these tasks.
- [Hyper HTTP/1 builder](https://docs.rs/hyper/1.11.1/hyper/server/conn/http1/struct.Builder.html#method.half_close)
  and resolved `src/server/conn/http1.rs`: the native default is `half_close = false`.
  Supporting a client that closes its write side while awaiting a response is a
  distinct configuration. `src/proto/h1/dispatch.rs` polls reads/keep-alive while
  managing pending response futures/bodies; actual disconnect timing is tested,
  not inferred as a universal property from the builder option.
- [hyper-util connection shutdown](https://docs.rs/hyper-util/0.1.20/hyper_util/server/conn/auto/struct.UpgradeableConnection.html#method.graceful_shutdown)
  and resolved `src/server/conn/auto/mod.rs`: graceful shutdown delegates to the
  selected native protocol connection. The connection future must continue to
  be polled. Axum's connection task, rather than Batter's request context, owns it.
- [Tokio TCP stream](https://docs.rs/tokio/1.53.1/tokio/net/struct.TcpStream.html)
  and resolved `src/net/tcp/stream.rs`: `AsyncWrite::poll_shutdown` shuts down the
  write direction. The fixture separately uses native `Shutdown::Both` and drops
  its client socket for a full local close, retaining reads for the half-close
  control. Local close is not proof of peer receipt or body-message completion.

The fixture reports terminal chunk/Content-Length framing, body destruction,
socket destruction/EOF and direct wrapper outcome separately. See
[ADR-009](../adr/009-http-lifetime-observations.md) for the measured ownership decisions.
No dependency or Cargo.lock change was needed.

## Axum operational defaults: exact native APIs (2026-09-10)

Before implementation of batter-7r3.4, inspected the downloaded primary crate
sources for **Axum 0.8.9** (`src/serve/mod.rs`, `src/routing/mod.rs`) and
**tower-http 0.6.11** (`src/request_id.rs`, `Cargo.toml`). Cargo subsequently
resolved tower-http 0.6.11 with only its request-id feature, UUID 1.26.0 and Axum
0.8.9 in the generated lockfile; it reported tower-http 0.7.1 as available.
This task selects the audited 0.6 API, not a general dependency refresh. No
foundation dependency on HTTP libraries was introduced. `http-body` 1.0.1 is an
adapter test dependency for a controlled native streaming body.

The [Tower HTTP request-ID source](https://docs.rs/crate/tower-http/0.6.11/source/src/request_id.rs)
shows SetRequestId retaining inbound headers and potentially an existing RequestId
extension. MakeRequestUuid calls native UUID v4 generation. The opt-in boundary
therefore uses that generator directly and replaces header/Tower/adapter values;
it does not deploy the preserving setter at an untrusted boundary.

The [Axum serve source](https://docs.rs/crate/axum/0.8.9/source/src/serve/mod.rs)
spawns native connection tasks and the graceful-signal listener. Graceful return
waits on native connection completion; aborting the direct serve future does not
join those tasks. Native accept errors are retried. This grounds the deliberately
limited register_http helper and the executed streaming-abort regression.

The [Axum routing source](https://docs.rs/crate/axum/0.8.9/source/src/routing/mod.rs)
applies layers to already assembled route/fallback services. That determines
`low_level::operational_http` placement, retained MatchedPath templates and 405/fallback
coverage. Versioned docs.rs web requests failed in this environment; exact local
Cargo source inspection, compilation and runtime tests supplied API evidence.

## Browser credential transport, 2026-09-15

- [Cookies: HTTP State Management Mechanism,
  draft-ietf-httpbis-rfc6265bis-22](https://datatracker.ietf.org/doc/draft-ietf-httpbis-rfc6265bis/)
  remains an active Internet-Draft in the RFC Editor queue. Its server syntax,
  cookie-name prefix, Secure, HttpOnly, SameSite, Domain, Path, Max-Age, and
  Expires sections inform the fixed host-only response contract. Its server
  profile prohibits more than one Set-Cookie field with the same cookie-name in
  one response; Batter checks that invariant before appending. The draft is
  cited as work in progress, not a final RFC.
- The living [WHATWG URL Standard](https://url.spec.whatwg.org/) defines URL
  origins and tuple-origin serialization. Batter delegates parsing and canonical
  ASCII origin serialization to `url` 2.5.8, then applies its narrower HTTPS or
  loopback-HTTP configuration policy.
- [Fetch Metadata Request Headers, W3C Working Draft 1 April
  2025](https://www.w3.org/TR/fetch-metadata/) defines `Sec-Fetch-Site` as a
  Structured Field token, names `cross-site`, `same-origin`, `same-site`, and
  `none`, and advises forward-compatible handling of unknown values. Batter's
  compatible mode ignores syntactically valid unknown tokens but rejects an
  explicit `cross-site`; its strict mode requires exact `same-origin`, and that
  mode is automatic for every custom-marker policy.
- [Upgrade Insecure Requests, W3C Candidate Recommendation 8 October
  2015](https://www.w3.org/TR/upgrade-insecure-requests/#preference) permits user
  agents to append `Upgrade-Insecure-Requests: 1` to navigation requests. This
  is the concrete counterexample to inferring script provenance or a completed
  CORS preflight from an otherwise non-safelisted, non-forbidden field name.
- [RFC 9651](https://www.rfc-editor.org/rfc/rfc9651.html) supplies the Structured
  Field token grammar used to distinguish a future Fetch Metadata token from a
  malformed, comma-list, or whitespace-containing field.
- [RFC 9111 section 5.2.2.5](https://datatracker.ietf.org/doc/html/rfc9111#section-5.2.2.5)
  defines the `no-store` response directive for private and shared caches and
  explicitly says it is not a sufficient privacy mechanism against malicious or
  compromised caches.
- The living [Referrer Policy specification](https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-same-origin)
  defines `same-origin` as sending referrer information only for same-origin
  requests. The living [Fetch Standard Origin-header
  algorithm](https://fetch.spec.whatwg.org/#origin-header) retains the serialized
  origin for a same-origin non-CORS mutation under that policy and uses `null`
  when the current URL is cross-origin. Batter selects this policy so private
  pages can submit same-origin HTML forms to an exact-origin mutation surface
  without leaking referrers cross-origin.
- The living [Fetch Standard](https://fetch.spec.whatwg.org/#x-content-type-options-header)
  defines the `X-Content-Type-Options: nosniff` response behavior. Batter emits
  that fixed field but makes no broader CSP or content-validation claim.
- [`cookie` 0.18.2](https://docs.rs/cookie/0.18.2/cookie/) reports Rust 1.56 and
  MIT OR Apache-2.0. Batter uses it with default features disabled for response
  serialization; signing, private jars, key expansion, and percent encoding are
  not enabled or exposed.
- [`url` 2.5.8](https://docs.rs/url/2.5.8/url/) reports Rust 1.63 and MIT OR
  Apache-2.0. Batter enables only its `std` feature and does not expose `Url` in
  public signatures.
- [`axum` 0.8.9](https://docs.rs/axum/0.8.9/axum/) reports Rust 1.80 and MIT.
  Public Router integration tests pin the actual middleware/layer behavior used
  by private responses and observation. The workspace minimum is Rust 1.98.1.

## Private-response referrer choice, 2026-09-27

Rechecked for `batter-lto` against the living specifications.

- The [Referrer Policy editor's draft](https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-no-referrer)
  defines `no-referrer` as sending no referrer information to any origin,
  including same-origin navigations, and
  [`same-origin`](https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-same-origin)
  as sending the full referrer URL only on same-origin requests. Its
  [delivery section](https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-delivery)
  also lists the `meta` element, `referrerpolicy` attributes, the `noreferrer`
  link relation and inheritance, so a response field cannot constrain page
  content. [Header parsing](https://w3c.github.io/webappsec-referrer-policy/#parse-referrer-policy-from-header)
  keeps the last recognized token across fields, and a redirect response
  [replaces](https://w3c.github.io/webappsec-referrer-policy/#set-requests-referrer-policy-on-redirect)
  the next request's policy. Batter emits one field with one recognized token.
- The HTML Standard [creates a document or worker policy
  container](https://html.spec.whatwg.org/multipage/browsers.html#creating-a-policy-container-from-a-fetch-response)
  whose referrer policy comes from the response's `Referrer-Policy` field.
- The Fetch Standard [Origin-header algorithm](https://fetch.spec.whatwg.org/#append-a-request-origin-header)
  consults the referrer policy only when response tainting is not `cors`, the
  method is neither `GET` nor `HEAD`, and the
  [request mode](https://fetch.spec.whatwg.org/#concept-request-mode) is not
  `cors`. There `no-referrer` always serializes `null`, and `same-origin`
  serializes `null` only for a cross-origin URL. Navigations, including HTML
  form submissions, use `navigate` mode, while a
  [`Request`](https://fetch.spec.whatwg.org/#dom-request) built from a URL
  string falls back to `cors` mode. `NoReferrer` therefore breaks exact-origin
  HTML form mutations but not CORS-mode script mutations.
- The [Fetch Metadata editor's draft](https://w3c.github.io/webappsec-fetch-metadata/#abstract-opdef-set-site)
  derives `Sec-Fetch-Site` from the request origin, its URL list and direct user
  navigation, not from the referrer policy, so strict custom-marker policies are
  unaffected by `NoReferrer`.

## Generic serving listeners and connection metadata, 2026-09-30

Rechecked for `batter-tc9w.7` against the resolved Axum 0.8.9 sources in the
locked registry, not the `latest` documentation.

- [`axum::serve::Listener`](https://docs.rs/axum/0.8.9/axum/serve/trait.Listener.html)
  (`src/serve/listener.rs`) requires `Send + 'static`, an
  `Io: AsyncRead + AsyncWrite + Unpin + Send + 'static`, an `Addr: Send`, and
  `accept(&mut self) -> impl Future<Output = (Io, Addr)> + Send`. Accept returns
  no error, so the trait's own text requires an implementation to log and retry
  instead; the pinned `TcpListener` and `UnixListener` implementations loop over
  `handle_accept_error`, which returns immediately for connection errors and
  otherwise logs and sleeps one second. A listener therefore cannot report an
  accept failure to Batter's component exit.
- `serve(listener, make_service)` (`src/serve/mod.rs`) accepts any such listener,
  and `Router<()>` implements `Service<IncomingStream<'_, L>>` for every
  `L: Listener` (`src/routing/mod.rs`). `WithGracefulShutdown` additionally
  requires `L::Addr: Debug`, which the adapter's public bounds pass through.
- `WithGracefulShutdown::run` selects between `listener.accept()` and the signal.
  When the signal wins it breaks the loop, so the accept future in progress —
  including a handshake awaited inside it — is dropped without being awaited,
  then the listener itself is dropped, and only afterwards does it wait for the
  spawned connection tasks to finish. Batter's registered task therefore releases
  a pending accept and the listener before it awaits connection completion, and
  still cannot claim that connection tasks or a listener's own spawned work
  terminated.
- [`Connected`](https://docs.rs/axum/0.8.9/axum/extract/connect_info/trait.Connected.html)
  (`src/extract/connect_info.rs`) is implemented for `IncomingStream<'_, L>` in
  exactly two shapes: `SocketAddr` for the concrete `TcpListener`, and `L::Addr`
  for `TapIo<L, F>` where `L: Listener`, `L::Addr: Clone + Sync + 'static` and
  `F: FnMut(&mut L::Io) + Send + 'static`. There is no blanket implementation for
  a bare custom listener, so `ListenerExt::tap_io` is the pinned route to connect
  info for one. `TapIo` keeps `Io` and `Addr` and runs its closure on each
  accepted `Io` after `accept` returns; an empty closure changes nothing
  observable, and the two `Connected` implementations produce the same
  `SocketAddr` for a `TcpListener`.
- Test-only transport material resolved with Cargo at the same date:
  `rcgen` 0.14.10, whose `generate_simple_self_signed` returns a
  `CertifiedKey { cert, signing_key }` and whose default features select `ring`,
  `rustls` 0.23.44 and `tokio-rustls` 0.26.5, all taken with `default-features =
  false` and the `ring` provider so no `aws-lc-rs` toolchain enters the graph.
  `rustls` 0.23.44 was already resolved for the workspace through SQLx's
  `tls-rustls-ring`. The suite selects the provider explicitly with
  `builder_with_provider`, so feature unification cannot make provider selection
  ambiguous. These crates are dev-dependencies of `batter-axum` only; no
  published package gains a TLS dependency.


### Optional rendered fallback (2026-09-30)

The lockfile still resolves Axum 0.8.9 and matchit 0.8.4. Rechecked the pinned
[Router source](https://docs.rs/axum/0.8.9/src/axum/routing/mod.rs.html) and
[path router](https://docs.rs/axum/0.8.9/src/axum/routing/path_router.rs.html):
`reset_fallback` resets root, nested and catch-all fallback routing while keeping
explicit routes, including their method routers. `fallback_service` installs a
new root and catch-all fallback. Layers affect routes present when added.
The optional boundary renderer therefore uses the existing root dispatch after
native routing; admitted inventories still select declared routes before the
renderer. The renderer's own router carries correlation/observation because the
dispatch service is installed after the native route layer. Root/nested guarded
fallback declarations are rejected with this mode. Local tests cover native and
declared matched-method dispatch, unmatched paths and probe/group validation.


### Sealed assembly and one-time client preparation (2026-10-05)

The lockfile still resolves Axum 0.8.9. Rechecked the pinned
[Router source](https://docs.rs/axum/0.8.9/src/axum/routing/mod.rs.html) for the
preparation an `AssembledHttp` consumed into `InProcessClient` must reproduce.
`Router::into_make_service` and `Router::into_make_service_with_connect_info`
both call `Router::with_state(())` before wrapping, with the comment that this
turns everything into a `Route` eagerly "rather than doing that per request";
the `Service<IncomingStream<'_, L>>` implementation that `axum::serve` uses
clones the router and calls `with_state(())` per accepted connection for the
same reason. `PathRouter::with_state` converts each `Endpoint::MethodRouter`
into a state-applied method router and leaves an `Endpoint::Route` alone, so a
layer that Axum applies lazily to a handler is constructed during preparation
rather than on every request. `Router<()>`'s `Service<Request<B>>`
implementation is always ready and dispatches through `call_with_state(req, ())`.

Rechecked at the same date, for the probe response policy, the pinned
[method routing source](https://docs.rs/axum/0.8.9/src/axum/routing/method_routing.rs.html):
`MethodRouter::layer` maps the layer over every method handler *and* over
`fallback`, and carries `allow_header` through unchanged, while
`MethodRouter::route_layer` deliberately leaves the fallback alone. A probe is
registered as `get(...)`, so the implicit `405` for an unsupported method comes
from that fallback. `HttpBoundary::with_probe_response_policy` therefore layers
the probes with `layer`, not `route_layer`, which is what lets the rejection
gain the policy headers while keeping its status and `Allow` header. Recheck
this when the Axum pin changes.

`InProcessClient::new` therefore calls `with_state(())` once and clones that
prepared router per request, which reproduces the served router's layer
construction count exactly; the layer-count regression in
[route group tests](../../crates/batter-axum/tests/route_groups/admitted.rs)
asserts it through the client instead of the previously exposed make-service.
Make-service stays unexposed, so no caller can serve the client. Recheck these
semantics whenever the Axum pin changes. No dependency or `Cargo.lock` change
was required.

### In-process routing state reuse (2026-11-13)

The lockfile resolves Axum 0.8.9, axum-core 0.5.6 and `http` 1.5.0; the
workspace enables Axum's default features, including `matched-path` and
`original-uri`. Read against those pinned sources for `batter-oj37`, where
`InProcessClient::request` refuses a request whose extensions carry routing
records from an earlier dispatch:

- [Router](https://docs.rs/axum/0.8.9/src/axum/routing/mod.rs.html)
  `call_with_state` tries the path router, then the fallback path router, then
  the catch-all fallback.
  [Path router](https://docs.rs/axum/0.8.9/src/axum/routing/path_router.rs.html)
  `call_with_state` first inserts `OriginalUri` unless one is present, so every
  dispatch carries it and an inherited one is kept. On a match it sets the
  matched path (not for the fallback router) and then calls
  `insert_url_params`. A path that neither router matches, such as `*`,
  reaches the catch-all fallback with `OriginalUri` alone; a local test captures
  that map.
- [URL parameters](https://docs.rs/axum/0.8.9/src/axum/routing/url_params.rs.html):
  the private `UrlParams` enum is `Params(Vec<..>)` or
  `InvalidUtf8InPathParam { key }`. `insert_url_params` extends an existing
  `Params` list and never resets it, keeps an existing invalid-UTF-8 record,
  and filters only the private nest-tail and fallback wildcard names. Named
  captures of the matched pattern and captures already in the list remain: a
  service mounted with `nest_service` at `/mounted/{id}` keeps `id`. Every
  match calls it, and with no earlier record it inserts the list whatever its
  length, so the written list is empty whenever the matched pattern has no
  named capture and no earlier list exists: an ordinary static route, a path
  fallback and a static `nest_service` mount alike; a local test captures a
  static route's empty list. An inherited list prepends another route's
  captures, and an inherited invalid record rejects a valid path.
- [Matched path](https://docs.rs/axum/0.8.9/src/axum/extract/matched_path.rs.html):
  `set_matched_path_for_request` prefixes the new pattern with an existing
  `MatchedPath` or private `MatchedNestedPath`, minus a nest-tail suffix, and
  writes `MatchedNestedPath` instead of `MatchedPath` for a `nest_service` tail.
  It is called only from the matching arm of the path router's
  `call_with_state`, immediately before `insert_url_params`, so the private
  record is never written without a path-parameter record.
- [Nested path](https://docs.rs/axum/0.8.9/src/axum/extract/nested_path.rs.html):
  `SetNestedPath` appends to an existing `NestedPath`.
- [Path extractors](https://docs.rs/axum/0.8.9/src/axum/extract/path/mod.rs.html):
  public `RawPathParams` reads `UrlParams` and returns `Ok` (possibly empty),
  `InvalidUtf8InPathParam`, or `MissingPathParams` only when the record is
  absent. `RawPathParamsRejection` is generated by axum-core's
  [composite rejection macro](https://docs.rs/axum-core/0.5.6/src/axum_core/macros.rs.html),
  which marks it `#[non_exhaustive]`; the client treats every result except
  `MissingPathParams` as present, so a new variant fails closed.
- [`http` extensions](https://docs.rs/http/1.5.0/src/http/extensions.rs.html):
  `Extensions` offers `insert`, `get`, `get_mut`, `get_or_insert*`, `remove`,
  `clear`, `is_empty`, `len` and `extend`, with no iteration or retain. A
  private type cannot be named for `remove`, so neither `UrlParams` nor
  `MatchedNestedPath` can be reset while keeping unknown application
  extensions, and only `clear` removes them, which also deletes application
  metadata. Neither crate offers a reset facility at these versions.

The four records the client checks, the path-parameter record through
`RawPathParams`, `MatchedPath`, `NestedPath` and `OriginalUri`, are therefore
the complete public view of routing state, and every map a `Router` dispatched
carries at least `OriginalUri`. The route-group tests in
[`reused_routing.rs`](../../crates/batter-axum/tests/route_groups/reused_routing.rs)
capture maps from routed, nested, invalid UTF-8, path fallback, catch-all and
native `nest_service` dispatches and assert the record set each carries.
Re-verify these facts, and those tests, whenever the Axum, axum-core or `http`
pin changes. No dependency or `Cargo.lock` change was required.

Rechecked on 2026-11-14 for `batter-nff2` and `batter-28kb`, with the lockfile
still resolving Axum 0.8.9. These facts describe private Axum internals and are
verified for 0.8.9 only. The workspace requirement `axum = "0.8.9"` also admits
later 0.8 releases in a consumer's own lockfile; a release that added a routing
record, or stopped writing `OriginalUri` or the path-parameter record on some
dispatch path, would not be detected by this check, and the route-group tests
run only against this workspace's lockfile. Detection for any later 0.8 release
is unverified. The same check now also refuses the adapter's own private
request records, which depend on no upstream behavior.

### PostgreSQL session-profile batching and idle authority (2026-10-06)

PostgreSQL 18 distinguishes the authenticated session identity from the active
execution identity: [SET SESSION AUTHORIZATION](https://www.postgresql.org/docs/18/sql-set-session-authorization.html)
sets both, whereas `SET ROLE` changes the current user. Changing the session
identity to another user requires an initially authenticated superuser. A direct
restricted-login regression therefore declares the effective role as the wrong
login, rather than relying on a session-authorization statement to succeed. Both
profile constructors must reject that declaration before protected work even
when role, schema and setting permissions are valid.

The lockfile still resolves SQLx 0.9.0; live regression execution uses PostgreSQL
18.6. PostgreSQL 18's [role inquiry](https://www.postgresql.org/docs/18/functions-info.html#FUNCTIONS-INFO-ACCESS-TABLE)
defines `pg_has_role(user, role, 'SET')` as permission to assume the role, unlike
plain membership or immediately inherited privileges. [REVOKE](https://www.postgresql.org/docs/18/sql-revoke.html)
can clear only SET OPTION while retaining membership. The
[role GUC check](https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/commands/variable.c)
uses `member_can_set_role`; reading the current role name does not repeat it.
Profile validation therefore checks SET permission in its existing statement,
including ordinary idle acquisition. This is a point-in-time check, not fencing
against subsequent changes or a new check on native fast acquisition.

PostgreSQL 18's [function expression initialization](https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/executor/execExpr.c)
checks function EXECUTE using the current user before evaluating any rows.
Setup therefore uses native `SET ROLE` before the batched `set_config` query,
preserving profiles whose login can assume the effective role without inheriting
its function grants. A separate live target revokes PUBLIC execution of
`set_config`, grants only the effective role, and covers `PgSessionProfile::new`
through direct setup and ordinary pool reuse.

PostgreSQL 18's [multi-statement simple-query contract](https://www.postgresql.org/docs/18/protocol-flow.html#PROTOCOL-FLOW-MULTI-STATEMENT)
and SQLx 0.9.0's local `sqlx-core/src/raw_sql.rs` agree that one raw SQL batch
executes in an implicit transaction. A later fixture-drop error therefore rolls
back an earlier function-grant restoration in the same batch. The live fixture
acknowledges restoration separately before its drop batch and retains both
errors. A test-owned function and an intentionally failing nonempty-schema drop
exercise this boundary without injecting failure into the built-in function ACL.

PostgreSQL's [SELECT evaluation contract](https://www.postgresql.org/docs/18/sql-select.html#SQL-SELECT-LIST)
places output-expression evaluation after sorting when those expressions are not
sort/group/distinct keys. Profile setup orders array rows by ordinality before
its volatile `set_config` output, preserving declaration order after the native
role switch. The name/value arrays are
built from one assignment sequence; fixed query width and two binds avoid the
former target-list ceiling without imposing a new profile-count limit. Settings
remain subject to native resource and value limits.

The [PostgreSQL 18 GUC implementation](https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/utils/misc/guc.c)
uses `ShowGUCOption` and `convert_int_from_base_unit` to display positive integer
timeouts in a divisible unit (`d`, `h`, `min`, `s`, `ms`), while zero has no suffix.
[Interval EPOCH extraction](https://www.postgresql.org/docs/18/functions-datetime.html#FUNCTIONS-DATETIME-EXTRACT)
returns total seconds as numeric; multiplying by 1,000 recovers milliseconds.
Native tests cover these forms, the accepted maximum and all four interval styles.

SQLx 0.9.0's pinned `sqlx-postgres/src/connection/{executor,mod}.rs` separately
awaits uncached statement preparation and nonempty cache-close synchronization.
The five reset policy statements and one ordinary-acquisition verification (plus
one native assignment batch for profiles with custom settings) are
statement accounting, not measured network-round-trip or latency
claims. Existing retirement, redacted setup failures and independent atomic/
snapshot reset ownership remain unchanged; see `batter-md9y` for executed evidence.

PostgreSQL 18's [GUC assignment implementation](https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/utils/misc/guc.c)
checks parameter SET ACLs for `PGC_SUSET` assignments; `PGC_USERSET` assignments
need no explicit grant. Reading `current_setting` does not repeat assignment
authority checks. The [auto_explain module](https://github.com/postgres/postgres/blob/REL_18_STABLE/contrib/auto_explain/auto_explain.c)
registers `auto_explain.log_analyze` as `PGC_SUSET`; the native regression preloads
it before checking revocation, distinguishing it from an unrestricted placeholder.
Idle acquisition reassigns current custom values through native `set_config` in
one ordered array batch, then verifies the whole policy in a separate command.
This preserves permission/check-hook semantics and detects value drift without
repeating reset or clearing the statement cache. Native fast paths and already
held leases retain their documented limits.

## Forced connection close at shutdown (2026-11-11)

Rechecked for `batter-9wig.1` against the resolved Axum 0.8.9 and Hyper 1.11.1
sources in the locked registry.

- Axum `src/serve/mod.rs`: `WithGracefulShutdown` stops accepting when the
  signal fires, drops the listener, and returns only after
  `close_tx.closed()`, that is after every spawned connection task has dropped
  its receiver. Each connection task selects the Hyper connection future
  against the signal and calls `graceful_shutdown` once. The builder is
  `hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())` with no
  timer, so Hyper's 30 second `header_read_timeout` default, which
  [requires a timer](https://docs.rs/hyper/1.11.1/hyper/server/conn/http1/struct.Builder.html#method.header_read_timeout),
  never applies. Axum offers no handle that ends an accepted connection.
- Hyper `src/proto/h1/conn.rs` and `dispatch.rs`: `disable_keep_alive` closes a
  connection only when it is idle or `has_initial_read_write_state`, which
  requires an empty read buffer. A partly received request head therefore keeps
  the connection open after graceful shutdown. While a response is being
  written and the request was read, `poll_read_keep_alive` calls
  `mid_message_detect_eof`, which reads from the transport (`force_io_read`)
  only while half-close is not allowed and its read buffer is empty
  (`conn.rs:487-493`). Bytes of a following request already buffered, or a read
  side Hyper has closed (`conn.rs:434-435`), leave it waiting with no transport
  interest, so a connection whose reads and writes were all ready can then wait
  on its response body alone. Every dispatcher pass still flushes
  (`dispatch.rs:172-175`), and with an empty write buffer `Buffered::poll_flush`
  calls the transport's `poll_flush` (`io.rs:271-275`) unless `pipeline_flush`
  is enabled, which Axum's builder leaves off. An I/O error from a read, write
  or flush ends the connection future with an error; Axum's task then logs at
  trace level and drops its receiver. Checked against Hyper 1.11.1 for the
  `batter-9wig` follow-up review.
- Axum `src/serve/mod.rs:388-414` calls `drop(close_rx)` before the pinned
  connection future leaves scope, so its graceful wait can return while that
  future is still being destroyed. Hyper `src/proto/h1/dispatch.rs:123-141`
  (`poll_catch`) does not clear the pending response body or the in-flight
  service future on a connection error, and `Dispatcher` drops its fields in
  order I/O, dispatch (in-flight future, then service), request-body sender,
  response body (`dispatch.rs:22-28`, `48-51`). Destroying the response body is
  therefore the last application-visible step, after Axum counted the
  connection finished. A task woken from a Tokio 1.54.1 worker goes to that
  worker's LIFO slot, which other workers cannot steal
  (`runtime/scheduler/multi_thread/worker.rs:1393-1407`), which usually hides
  the gap behind a blocking destructor; `block_in_place` moves that slot to the
  stealable queue (`worker.rs:479-485`), and the regression uses it. Checked on
  2026-11-13.
- Hyper has no write timeout. A peer that stops reading leaves the connection
  future pending in `poll_flush` for as long as TCP keeps the connection.
- The completion tokens are those of a Tokio `tokio-util` 0.7.20
  `TaskTracker` (`task/task_tracker.rs`): `token` counts a holder until it is
  dropped, and `wait` resolves once the tracker is closed and no token or task
  remains, so the server closes it after Axum's graceful return and waits.
  The gate records each I/O poll's task in an `atomic-waker` 1.1.2
  `AtomicWaker`, whose `register` and `wake` are read-modify-writes of one
  atomic state: a wake that follows a registration sees its waker, and a
  registration that follows a wake is ordered after the store of the closed
  flag that preceded that wake, so the poll's later read of the flag sees it.
  Checked on 2026-11-14.
- `serve_connection_with_upgrades` resolves its connection future when the
  upgrade is handed over, so an upgraded connection no longer holds Axum's
  graceful wait. At that point Hyper's `UpgradeableConnection` takes the
  connection and calls `into_inner`, keeping only the I/O and read buffer and
  discarding the dispatcher with its service, in-flight future and response
  body (`server/conn/http1.rs:555-562`, `proto/h1/dispatch.rs:102-105`), so
  every completion token an upgraded connection held is released at the
  upgrade. Source reading against Hyper 1.11.1 on 2026-11-14; no upgrade is
  exercised.
- Hyper `src/proto/h1/dispatch.rs` `poll_write`: a response body frame error
  becomes `Error::new_user_body` and ends the connection future, so a chunked
  message whose body errors receives no final chunk. It polls the body only
  while `can_write_body` holds and the write buffer accepts more, so a body is
  not polled while its peer is not reading. Checked for `batter-9wig.6`; a
  real-socket test asserts the missing final chunk.
- Hyper `poll_write` stops polling a body without asking for its end in three
  cases: once `is_end_stream` reports the end after a data frame
  (`dispatch.rs:408-417`), once `can_write_body` is false because the
  advertised length has been written (`dispatch.rs:391-397`), and after a
  trailers frame (`dispatch.rs:426-430`). A body that yields its end with a
  `Content-Length` still outstanding makes `end_body` fail:
  `Encoder::end` returns `NotEof` for `Kind::Length(n)` (`encode.rs:124`) and
  `end_body` maps it to a body-write-aborted error and closes writing
  (`conn.rs:807-809`). A short final chunk after `is_end_stream` is written by
  `write_body_and_end`, which closes writing because `encode_and_end` returns
  false for a chunk shorter than the remaining length (`conn.rs:764-781`,
  `encode.rs:248-251`). Either way the peer receives a truncated
  message, so the owned body reports such an end as `failed`. Checked against
  Hyper 1.11.1 on 2026-11-12; real-socket tests assert both short ends.
- A body that already reports `is_end_stream` when Hyper writes the head is
  treated as no body at all (`dispatch.rs:366-368`): a declared non-zero
  `Content-Length` is skipped with a warning (`role.rs:785-795`) and the head
  carries `content-length: 0` (`role.rs:942`), so the peer receives a complete
  empty response. The owned body still produced none of the declared length
  and reports `failed`. Checked on 2026-11-14; a real-socket test asserts the
  empty framing and the event.
- Hyper writes no response body, whatever length is declared, to a HEAD
  request, for a 2xx answer to CONNECT and for 1xx, 204 and 304 statuses
  (`role.rs:515-527`, `can_have_body`, forcing the body to zero at
  `role.rs:965`). Axum 0.8.9 also replaces a HEAD response's body with an empty
  one after setting its length (`routing/route.rs:166-171`). The owned body
  therefore takes no advertised length from such a response. Checked on
  2026-11-12 and 2026-11-14; in-process tests cover a 304, a 204, a HEAD
  response and a 2xx answer to CONNECT. A final 1xx other than 101 is never
  written at all: Hyper replaces it with a 500, drops the body and reports
  `unsupported_status_code` (`role.rs:403-408`), and Axum 0.8.9's
  `RouteFuture` passes such a status through, rewriting only a 2xx answer to
  CONNECT and top-level heads (`routing/route.rs:146-175`), so the registered
  server records that head as refused. Checked on 2026-11-15; a real-socket
  test returns a 103 over a pending body and observes `failed`.
- Hyper frames a body whose size it does not know by the `Content-Length`
  header present when it encodes the head (`role.rs:746-766`), and Axum 0.8.9
  applies a tuple's headers after the inner response is built
  (`axum-core` `response/into_response.rs:396-416`,
  `response/into_response_parts.rs:149-157`). A length declared after
  `into_streaming_response` returns therefore frames the message, so the owned
  body takes its advertised length from the response request admission
  returns. `http` 1.x `Response::into_body` discards the response's parts,
  extensions included, so the started body hands its framing over through a
  private per-request record rather than the response. Checked on
  2026-11-12 and 2026-11-13; real-socket tests cover a length declared through
  a tuple and on a response rebuilt around the body, both short and met.
- On the registered server the message that carries the body decides
  instead. Hyper 1.11.1's dispatcher makes every call into a response body
  synchronously on the connection task: `is_end_stream` and `size_hint` before
  it writes the head, `poll_frame` while it writes the body, and the body's
  destruction once it stops (`dispatch.rs:356-447`). Each response future
  therefore computes the framing and refusal from the request head and the
  response it hands Hyper, after every layer, and that response's body makes
  them current in a thread-local around each such call, so an owned body
  reached by one, through whatever layers wrap it, adopts the framing of the
  message that actually carries it. That reaches admission polled on a task a
  layer spawned with `tokio::spawn(next.run(request))`, a nested admission and
  an in-process response a served handler returns, and misses a body a layer
  polls on another task than the connection's. Application code also runs
  inside such a call, so an owned body runs its source with no framing
  current, and a body started while one is current, such as by a stream that
  dispatches in-process, never adopts. Checked on 2026-11-15 and 2026-11-16;
  real-socket tests cover the spawned, nested and returned in-process cases,
  an in-process body the handler keeps, one a polled stream starts and one an
  owned source forwards. Dispatch asks `is_end_stream` before anything else
  and writes an ended body as none (`dispatch.rs:367-379`); `Server::encode`
  then skips each `Content-Length` unparsed, except answering HEAD, where it
  writes the value and sets the length as written (`role.rs:784-804`), so a
  later length header is refused. Checked on 2026-11-16 against an HTTP/1.0
  `Content-Length: 0` before `Transfer-Encoding: chunked`, written as a
  complete empty response. Hyper encodes that
  response's headers: `Server::encode` (`role.rs:653-940`) frames a body of
  unknown size by a `Content-Length` it parses with `from_digits`
  (`headers.rs:66-68`, `101-123`: plain digits, no sign, whitespace or
  overflow), requires repeated values to match (`role.rs:756-781`), refuses
  an unparsable one, and chunk-encodes under any `Transfer-Encoding` unless
  the answer is HTTP/1.0 or bodyless, where it drops that header
  (`role.rs:806-830`). With both headers, a `Content-Length` written before
  `Transfer-Encoding` refuses the message in every answer (`role.rs:806-810`),
  while one written after it refuses the message only in an answer that may be
  chunked, because an HTTP/1.0 or bodyless answer drops the leading
  `Transfer-Encoding` (`role.rs:706-710`). The answer's version is the
  response's own (`dispatch.rs:600-610`) except that `enforce_version` forces
  HTTP/1.0 for an HTTP/1.0 request (`conn.rs:692-704`). A body of exact size is
  framed by that size whatever `Content-Length` says, which is written
  unchanged and checked only by a debug assertion (`role.rs:712-744`); the
  owned body judges such a misdeclared response by the declared length, which
  is what the peer reads. Axum 0.8.9's `Route` adds a
  `Content-Length` for a body of exact size unless one is present
  (`routing/route.rs:167`, `190-207`), and `Router::layer` wraps each route in
  another `Route`, so it does so after every router layer, even beside
  `Transfer-Encoding`; Hyper then refuses the message and the body is dropped
  unpolled, which the owned body reports `failed` from the refusal the
  registered server records from that head. Hyper parses the headers before
  its no-body rule (`role.rs:965`), so a 204 or 304 refuses an unparsable
  length too, and a 2xx answer to CONNECT starts with its length counted as
  written (`role.rs:396-401`), so any length header there is refused. Hyper also discards an empty data chunk and polls the body again at
  once without yielding (`dispatch.rs:420-423`), so the owned body treats one as
  no progress, but ends a message whose final data frame is empty at once
  (`dispatch.rs:410-415`), as the owned body does. Checked on 2026-11-14; unit tests cover the parsing rules, and
  real-socket tests cover a length a layer outside admission declares and the
  refused `Transfer-Encoding`.
- Hyper answers an HTTP/1.0 request in HTTP/1.0 (`conn.rs:692-699`,
  `enforce_version`), as it does a response built as HTTP/1.0, and, with no
  declared length, delimits the body by
  closing the connection (`role.rs:921-925`, `Encoder::close_delimited`). A
  body error still closes the connection (`dispatch.rs:401-405`), so such a
  peer receives an orderly end of stream after the data already written and
  cannot tell an interrupted body from a complete one; a declared length keeps
  the shortfall visible. Checked on 2026-11-12 and 2026-11-14; real-socket
  HTTP/1.0 tests observe the clean close without a declared length and, with a
  declared `Content-Length`, a message framed by it that reaches the peer
  shorter than declared.

Batter therefore fails the accepted connection's own `AsyncRead`/`AsyncWrite`
operations instead of owning the accept loop. A connection need not be waiting
in the transport when the gate closes, so the gate records the task of every
I/O poll, not only a pending one, and wakes it; that task's next pass flushes
and fails. Local real-socket tests observed the pending body, the stalled
reader and the half-sent head each holding the wrapper until abort without the
close and ending inside the cancel allowance with it; a pending body after
pipelined request bytes did the same when only pending polls were recorded.
HTTP/2 was not exercised; of an upgraded connection only its I/O type and the
recovery of its socket were (below). Axum 0.8.9's `serve`
uses hyper-util's automatic builder without `http1_only`
(`serve/mod.rs:391-394`), so it serves HTTP/2 whenever `hyper-util`'s `http2`
feature is unified into the build. Hyper's HTTP/1 server parses only
HTTP/1.0 and HTTP/1.1 requests and writes a response built as HTTP/2 as
HTTP/1.1 (`role.rs:428-435`), so the owned body's framing mirror applies only
to those request versions. Checked on 2026-11-16.

Rechecked on 2026-11-18 for `batter-9wig.14`, against the same locked sources:

- The owned response body no longer depends on the Hyper encoder and refusal
  rules recorded above, nor on Hyper calling into a body synchronously on the
  connection task. Those notes stay as the dated record of what was read; the
  adapter stopped mirroring them (`batter-9wig.11`). The outcome now follows
  the length the builder's own response declares, by HTTP's rules rather than
  one implementation's: `Content-Length = 1*DIGIT`
  ([RFC 9110, section 8.6](https://www.rfc-editor.org/rfc/rfc9110#section-8.6)),
  and no content in a response to HEAD, a 2xx response to CONNECT, or a 1xx,
  204 or 304 response
  ([section 6.4.1](https://www.rfc-editor.org/rfc/rfc9110#section-6.4.1)). The
  outcome rule still relies on one Hyper fact, the reason a declared length
  completes a body at all (the owner's handling of empty frames, trailers and
  body errors relies on the facts recorded in the bullets above): its HTTP/1
  dispatcher asks `is_end_stream` once before writing the head and, only if
  the body is not at its end, `size_hint` once (`dispatch.rs:367-379`; a body
  already at its end is written as no body and never asked its size), and
  stops polling
  once a known length is written. Real-socket tests observe a body whose size
  turns exact only after the hand-over written with `content-length: 5` and
  reported `dropped`, and a stream that produced the length its builder
  declared reported `completed`.
- Axum 0.8.9 wraps each accepted connection's I/O in `TokioIo` and serves it
  with `serve_connection_with_upgrades` (`serve/mod.rs:367`, `396`), and
  `TapIo` keeps its listener's `Io` type (`serve/listener.rs:121-127`). The
  I/O inside an HTTP/1 upgrade is therefore `TokioIo<L::Io>` for the listener handed
  to `serve`, which hyper-util 0.1.20's
  `server::conn::auto::upgrade::downcast::<T>` recovers by exact type from its
  private `Rewind<T>` (`server/conn/auto/upgrade.rs:22-47`). Wrapping the
  listener for the forced close makes that type
  `TokioIo<ForcedCloseIo<L::Io>>` through both registrations, so a downcast to
  the listener's bare type returns `Err`. A real-socket test observes both
  downcasts, the wrapped socket's peer address read through `get_ref`, and a
  write on the recovered socket after the
  server shut down joined.

## RateLimit header fields, draft revisions -11 and -12 (2026-11-27)

Checked for `batter-39wm.9` on 2026-11-27 against the
[datatracker record](https://datatracker.ietf.org/doc/draft-ietf-httpapi-ratelimit-headers/)
and the plain-text revisions
[`-11`](https://www.ietf.org/archive/id/draft-ietf-httpapi-ratelimit-headers-11.txt)
and [`-12`](https://www.ietf.org/archive/id/draft-ietf-httpapi-ratelimit-headers-12.txt).
The datatracker lists `-12` as the latest version of an active httpapi working
group Internet-Draft, with IESG state "I-D Exists" and no intended RFC status
recorded; the draft's own header says Standards Track. It is work in progress,
not an RFC, and no `-13` was published. `-11` is dated
23 May 2026 and expired on 24 November 2026; `-12` is dated 20 November 2026 and
expires on 24 May 2027. Both cite [RFC 9651](https://www.rfc-editor.org/rfc/rfc9651)
for Structured Field syntax, whose Integer range is the
`MAX_STRUCTURED_FIELD_INTEGER` bound `runlimit-http` enforces.

`RateLimit-Policy` parameters, identical in both revisions (`-11` section 3.1,
`-12` section 2.1):

| Key | Requirement | Meaning | `runlimit-http` |
| --- | --- | --- | --- |
| `q` | required | quota in quota units, a non-negative Integer | `RateLimitPolicy::quota` |
| `qu` | optional | quota unit String; default `requests` | omitted |
| `w` | optional | time window, a non-zero Integer of seconds, no sub-second precision | exact whole seconds of `quota_period`, else `QuotaPeriodNotWholeSeconds` |
| `pk` | optional | partition key, a Byte Sequence | omitted |

`RateLimit` parameters (`-11` section 4.1, `-12` section 3.1):

| `-11` key | `-12` key | Requirement | Meaning | `runlimit-http` |
| --- | --- | --- | --- | --- |
| `r` | `a` | required | available quota, a non-negative Integer of quota units | `-11`: allowance's `available`, or `0` when exhausted. `-12`: allowance's `available`; a denial has no field, since it proves only that its cost did not fit |
| `t` | `w` | optional | effective window: "the number of seconds within which the client can use no more than the available quota", a non-negative Integer compatible with delay-seconds | `-11`: `Delay::seconds` of the replenishment or retry delay, rounded up. `-12`: omitted, since an allowance's delay is the time to full capacity, which is that window only when the whole quota returns at once |
| `pk` | `pk` | optional | partition key, a Byte Sequence | omitted |
| none | `c` | optional | "the cost of the corresponding request in quota units", a non-negative Integer (`-12` section 3.1.4) | omitted: a decision does not carry its check's cost |

Other differences that bear on the encoder:

- `-11` requires each `RateLimit-Policy` item to be a String and calls other
  parameters comments. `-12` accepts Tokens or Strings for both fields, compares
  policy identifiers case-insensitively and says "Servers MUST NOT generate
  multiple items in the same field whose policy identifiers are equivalent"
  (section 2.1), and makes recipients ignore unknown parameters. Both modules
  emit one String member per call; the application combines members and keeps
  their names distinct beyond ASCII case.
- `-12` section 4 adds a `RateLimit-Partition` field whose items name a policy
  and declare its partition dimensions. A Boolean dimension such as `user_id`
  varies across partitions and builds `pk` when both fields are sent (section
  4.2); a valued one such as `method=GET` means the policy "applies only to
  requests where that dimension matches the specified value", so a client can
  tell before sending whether it is relevant (section 4.1), with or without
  `pk`. A Runlimit subject is an opaque derived key and a policy does not
  record which requests the application routes to it, so `runlimit-http` does
  not implement this field; an application that knows those dimensions can
  send it.
- `-12` section 5 says servers "SHOULD avoid returning RateLimit header fields
  in redirection responses"; `-11` section 6 only advised care. Response
  selection stays with the application.
- Both revisions say a `Retry-After` value "SHOULD NOT reference a point in time
  earlier than the end of the effective window" and that clients "MUST NOT
  assume that all its service limit will be fully restored" after it. `-11`
  rounds the window up, which keeps it no earlier than the backend's own
  delay; `-12` states no window, and a denial's `Retry-After` comes from its
  retry delay.
