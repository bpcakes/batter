# batter-axum

Axum 0.8 integration for the `batter` Tokio foundation. Import its API from
`batter_axum`. This separate dependency provides request readiness/deadline
policy, operation context extensions, sanitized infrastructure failure rendering,
HTTP observations, trusted server correlation, dependency readiness and supervised
native serving. The `browser` module separately provides validated browser-cookie,
mutation-signal and private-response header mechanics.

This crate follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Windows is unsupported and not planned.

## Browser credential transport

`batter_axum::browser` keeps opaque browser credential transport mechanical and
leaves credential meaning application-owned. `BrowserOrigin::https` accepts one
canonical HTTPS origin; `BrowserOrigin::loopback_http` is the explicit local-only
HTTP path. Both require explicit `scheme://authority` input and reject reverse
solidus or raw non-root paths before URL recovery/normalization. `BrowserCookie`
always emits a host-only `Path=/` cookie, requires an
exact `__Host-` name and Secure under HTTPS, rejects browser-reserved secure
prefixes under loopback HTTP, enforces HttpOnly for `__Host-Http-`, and makes
SameSite, HttpOnly visibility, and lifetime explicit. Setting and removal
append `Set-Cookie` fields instead of replacing siblings, but reject an
existing field with the same case-sensitive cookie name before mutation.

Handlers read cookies by extracting `BrowserCredentials`, which a route
group's `BrowserPolicy` grants only where it accepts ambient browser
credentials (see [HTTP boundary and route groups](#http-boundary-and-route-groups)), and calling
`credentials.cookie(&name, policy)`. The read examines every Cookie field,
rejects duplicate target names and non-UTF8 fields, and returns the unchanged
borrowed opaque value. `Strict`
uses Batter's narrower unquoted token/value subset for every pair, so it is
appropriate only when the application controls the whole cookie jar and can
reject otherwise RFC-valid quoted values. `TargetOnly` ignores invalid
unrelated pairs while retaining all target and ambiguity checks. An empty target
remains a present opaque value for the application credential parser to classify.

For an exact-origin JSON surface:

```rust
use batter_axum::browser::{BrowserOrigin, FetchSitePolicy, MutationPolicy};

fn build_policy() -> Result<MutationPolicy, Box<dyn std::error::Error>> {
    Ok(MutationPolicy::exact_origin(BrowserOrigin::https(
        "https://app.example",
    )?)
    .with_fetch_site(FetchSitePolicy::RejectCrossSite)?
    .require_json()?)
}
```

For a custom marker, start from
`MutationPolicy::required_header(RequiredHeader::new(...)?)`. That constructor
automatically requires exactly one `Sec-Fetch-Site: same-origin`; adding a
marker to an exact-origin policy also strengthens any compatible Fetch Metadata
check to that strict mode. The marker can therefore never be the only cross-site
defense. Every configured category is required; checks always run in Origin,
Fetch Metadata, marker, then content-type order. Marker construction rejects
CORS-safelisted and browser-controlled names, plus values that Fetch would
normalize before sending. An accepted name is script-settable and non-safelisted,
but that alone does not prove browser provenance or preflight: user agents can
attach other non-safelisted fields. A marker policy fails closed when Fetch
Metadata is absent, so its mutation URL must be potentially trustworthy and its
supported browsers must emit `Sec-Fetch-Site`. The optional JSON check parses
the complete RFC 9110 media type and parameter byte grammar, not merely an
`application/json` prefix.

On the canonical path, a route group's `BrowserPolicy` installs the private
headers and mutation checks; see [route groups](#http-boundary-and-route-groups).
In a manual composition, wrap assembled private routes and their fallback with one
`.layer(browser::PrivateResponsePolicy::...)`, choosing the referrer policy
deliberately for that route group. Every policy overwrites
`Cache-Control: no-store` and `X-Content-Type-Options: nosniff`; only the two
referrer policies that never send referrer information cross-origin are
representable. `SameOriginReferrer`, the default, keeps the serialized `Origin`
on same-origin HTML form posts, as `MutationPolicy::exact_origin` requires; a
non-CORS form post to a different origin carries `Origin: null`. `NoReferrer`
also withholds same-origin referrers, so every HTML form post, even a
same-origin one, carries `Origin: null` and fails an exact-origin check; use
CORS-mode `fetch` mutations or a custom-marker policy on those pages.
`Sec-Fetch-Site` is unaffected. The field only sets the document's initial
policy; page markup and `fetch` options can still change it. Applying either
policy keeps an existing all-`no-referrer` field, so an outer layer cannot
weaken an inner `NoReferrer` choice. The compatibility
`middleware::from_fn(browser::private_response)` applies `SameOriginReferrer`.
Put mutation rejection inside the layer so rejection responses receive the
headers, and put `low_level::observe_http` outside it to observe the final
application-selected status once. An outer short-circuit that does not call the
private layer cannot receive its headers.

These helpers do not authenticate a caller, distinguish a browser from a
non-browser client, select routes, configure CORS or
proxies, create or compare CSRF tokens, parse application credentials, revoke
server state, or define response bodies. SameSite and Fetch Metadata remain
defense-in-depth signals; `Cache-Control: no-store` is not a complete privacy
guarantee.

## HTTP boundary and route groups

Construct each configured route with `ProbePath::new`, then use
`HttpBoundary::new(RequestPolicy)` with `with_liveness` and `with_readiness`, or
their rendered variants for application probe bodies, build application routes
with `GuardedRouter`, and call `assemble(guarded)`.
`ProbePath` rejects captures, wildcards and other
non-literal route syntax before Axum can mount it. The fallible probe-registration
methods reject a repeated path across all probe kinds before Axum routing can
panic. Awaited assembly reserves each complete probe route identity and returns
a sanitized error if any guarded literal, capture or wildcard route can match
it. `GuardedRouter` retains identities through route, merge and typed nesting;
opaque `nest_service` input is unavailable because it cannot disclose its
routes. Assembly queries only a library-owned inert inventory, so it does not
poll application handlers, fallbacks or middleware. The boundary mounts probes outside admission,
applies admission to every guarded route plus its default, custom, nested and
method fallbacks, and installs server correlation with the single HTTP observer
outermost; the order cannot be changed by the caller. Register the result with
`AssembledHttp::register_in`.
Probes receive HTTP status/outcome/latency events without acquiring an execution
policy. Guarded fallbacks and rejected requests are observed too, but the
fallback remains inside admission and is rejected while the process is not
accepting work.

`HttpBoundary::new` also accepts a `GroupPolicy`, and `with_group` adds named
`RouteGroup`s. The routes passed to `assemble` are the group named `default`.
Each group has its own `RequestPolicy`, for example a longer upload budget, and
an optional `BrowserPolicy`. From the outside in, the boundary installs server
correlation with the single HTTP observer, then for each group its
`PrivateResponsePolicy` headers when it has a browser policy, lifecycle
admission with the group's response-construction deadline, `MutationPolicy`
checks on every method other than GET, HEAD, OPTIONS and TRACE when configured,
and finally the application's own layers and handlers. The private headers
therefore cover the group's admission, deadline, method and mutation
rejections, and the mutation renderer receives the admitted request's
metadata. `BrowserPolicy::with_mutation_checks` takes the application's
renderer for the sanitized `MutationRejection`;
`BrowserPolicy::without_mutation_checks` takes a `MutationCheckWaiver` stating
why the group needs no check. There is no empty browser policy and no unstated
waiver.

The same choice decides which requests may present cookies through the
`BrowserCredentials` extractor. The group's gate records its decision from the
method the request arrived with, before any application layer runs:

| Group policy | Safe methods | Other methods |
| --- | --- | --- |
| `with_mutation_checks` | presented | presented once the checks pass |
| `without_mutation_checks(_, ApplicationChecksMutations)` | presented | presented; the application verifies the request |
| `without_mutation_checks(_, NoAmbientCredentials)` | presented | refused: `UncheckedMutation` |
| no browser policy, or outside every group | refused: `NoBrowserPolicy` | refused: `NoBrowserPolicy` |

A refusal is a composition error and answers the sanitized 500 Problem JSON,
whether or not the request carried a cookie; extract
`Result<BrowserCredentials, BrowserCredentialsRejection>` to render it in the
application's envelope. A cookie session on a group without mutation checks
therefore needs the visible `ApplicationChecksMutations` waiver.
`low_level::read_unchecked_cookie` reads any header map without that decision
and leaves the forgery check with the caller.

Only the default group may declare a root or nested fallback, so every
unmatched path reaches the default fallback inside the default group's
admission, even under a named group's route prefix. A named group needs at
least one route and a unique name of 1–96 ASCII alphanumeric, `.`, `_` or `-`
bytes; `with_group` rejects other groups before routing. Assembly rejects a
probe path that any group's route can match, and two groups whose routes can
match the same request path, even with different methods. The sanitized
`BoundaryAssemblyError::OverlappingGroupPaths` names both groups. Overlap is
decided from the retained route patterns and confirmed by routing the shared
path through each pattern alone; no application code runs. If a request URI
cannot preserve that shared path verbatim, assembly conservatively rejects the
overlap before native merging, where even unreachable route literals can collide.

```rust
use axum::{response::IntoResponse, routing::{get, put}};
use batter_axum::{
    BrowserPolicy, GroupPolicy, GuardedRouter, HttpBoundary, RequestPolicy, RouteGroup,
    browser::{BrowserOrigin, MutationPolicy, PrivateResponsePolicy},
};

async fn assemble(
    ordinary: RequestPolicy,
    uploads: RequestPolicy,
    account: RequestPolicy,
) -> Result<batter_axum::AssembledHttp, Box<dyn std::error::Error>> {
    let browser = BrowserPolicy::with_mutation_checks(
        PrivateResponsePolicy::SameOriginReferrer,
        MutationPolicy::exact_origin(BrowserOrigin::https("https://app.example")?),
        |rejection, _parts| (rejection.status(), rejection.code()).into_response(),
    );
    let upload_routes = GuardedRouter::new().route("/uploads/{name}", put(|| async { "stored" }));
    let account_routes = GuardedRouter::new().route("/account", get(|| async { "profile" }));
    Ok(HttpBoundary::new(ordinary)
        .with_group(RouteGroup::new("uploads", uploads, upload_routes))?
        .with_group(RouteGroup::new(
            "account",
            GroupPolicy::browser(account, browser),
            account_routes,
        ))?
        .assemble(GuardedRouter::new().route("/work", get(|| async { "ok" })))
        .await?)
}
```

### Admitted request context

Guarded handlers and route layers extract `AdmittedRequest`, one value with the
request's `OperationContext`, the `CorrelationId` its operational wrapper
generated and the admission policy's `RequestInterruptionResponder`:

```rust
use axum::response::{IntoResponse, Response};
use batter_axum::AdmittedRequest;
use batter_core::operation::OperationError;
use std::convert::Infallible;

async fn work(admitted: AdmittedRequest) -> Response {
    let request_id = admitted.correlation_id().to_string();
    match admitted
        .context()
        .run("demo.read", |_scope| async { Ok::<_, Infallible>("ok") })
        .await
    {
        Ok(body) => ([("x-demo-request", request_id)], body).into_response(),
        Err(OperationError::Interrupted(reason)) => {
            admitted.interruption_responder().render(reason)
        }
        Err(OperationError::Failed(never)) => match never {},
    }
}
```

Only admission creates the value, and only inside the `operational_http`
wrapper that generated the request's correlation, which the boundary always
installs. Its type is not `Clone` and has no public constructor, so no
application layer can construct it or insert it into request extensions. The
extractor reads admission's private record, so layers that insert, replace or
remove the native `OperationContext`, `CorrelationId` or
`RequestInterruptionResponder` extensions cannot change it. A handler reached
without admission, such as a route added to the assembled router, answers
`AdmittedRequestRejection`: the fixed 500 Problem JSON of
`HttpFailure::Internal`, instead of Axum's missing-extension text, which names
the missing type. To migrate, replace `Extension<OperationContext>`,
`Extension<CorrelationId>` and `Extension<RequestInterruptionResponder>`
handler arguments with one `AdmittedRequest` and its three accessors. The raw
extensions remain for Batter's adapters and existing handlers.

### Bodies that outlive their handler

The request's context ends when the handler returns: admission cancels it, and
Hyper polls the body afterwards on its own connection task. A stream that kept
`admitted.context()` therefore finds its first step already interrupted. For a
body still being produced when the handler returns (server-sent events, a
chunked export, a proxied download), hand it to the library instead:

```rust
use axum::{body::{Body, Bytes}, response::Response};
use batter_axum::{AdmittedRequest, BodyBudget};
use batter_core::operation::OperationError;
use futures_util::stream;
use std::{convert::Infallible, io, time::Duration};

async fn export(admitted: AdmittedRequest) -> Response {
    let budget = BodyBudget::new(Duration::from_secs(600), Duration::from_secs(30))
        .expect("a positive total longer than the idle bound");
    admitted.into_streaming_response(budget, |scope| {
        Body::from_stream(stream::unfold((scope, 0_u32), |(scope, index)| async move {
            if index == 1_000 {
                return None;
            }
            let step = scope
                .context()
                .run("export.chunk", |_step| async move {
                    Ok::<_, Infallible>(Bytes::from(format!("chunk {index}\n")))
                })
                .await;
            match step {
                Ok(chunk) => Some((Ok(chunk), (scope, index + 1))),
                // An error, not a normal end, so the message stays visibly
                // truncated to an HTTP/1.1 peer. The transport stops polling
                // after it.
                Err(OperationError::Interrupted(reason)) => {
                    Some((Err(io::Error::other(reason.to_string())), (scope, index)))
                }
                Err(OperationError::Failed(never)) => match never {},
            }
        }))
    })
}
```

`BodyBudget::new` requires a positive total of at most one year and a
positive idle bound strictly shorter than it, so the idle bound can end a body
before the total does; equal bounds are rejected as `TooLarge`.
`into_streaming_response` consumes the admitted request and accepts anything
that is `IntoResponse`, including `axum::response::Sse`. The closure receives a
`BodyScope`:

- `scope.context()` lives until the body ends, the budget's total bound passes
  or the process forces cancellation. It starts from the request's own
  admission, so a body that begins while the process drains is not refused.
  A clone kept beyond the body observes the body's end as cancellation.
  One request starts at most one owned body, and only while its response is
  being constructed: a second call, even on another extraction of the same
  request, or a call on a request kept after its response gets a scope that
  is already cancelled. A body with content ends at its first poll,
  truncated, and every refused start that does not panic is reported
  `cancelled`, including an empty body the transport never polls.
- `scope.shutdown()` observes drain. Ending at drain is the stream's decision:
  an event stream usually ends there so its client reconnects elsewhere, a
  download does not. The runnable `http_service` example's `/events` route
  shows the first.

The library then owns the body whether or not the stream cooperates. A wait for
the next frame longer than the idle bound, the total bound and forced
cancellation each end it with a body error at a poll: the library wakes a
poll it left pending, a holder not waiting on one meets the bound at its next
poll, and a body that is not polled again ends only when it is
destroyed, by the outcome rule below, which reads cancellation and the total
bound but not the idle bound. What the peer sees after such an error is the
transport's to decide. In the HTTP/1.1 cases exercised, a response sent
chunked and one framed by a `Content-Length` its body had not yet produced,
Hyper ended the connection without completing the message, so the peer saw a
truncated message and no final chunk it could take for a complete one. The
exception is an HTTP/1.0 answer: Hyper answers an HTTP/1.0 request in HTTP/1.0,
as it does a response the application builds as HTTP/1.0, and there a
response sent without a `Content-Length` ends when the connection closes, so
that peer cannot tell the library's truncation from the message's end. Make
sure the response carries a `Content-Length` where an HTTP/1.0 peer, such as
a proxy speaking HTTP/1.0 upstream, must detect it. Both bounds
are checked before and after each poll of the source, so a frame that became
ready, or that a poll outlasting the bound returned, only after its wait
expired does not extend the body, and an error such a poll returned is
reported as that bound; the library destroys such a rejected answer as it
does the source. A wait starts with the poll that first asks for the next
frame, so synchronous work inside that poll counts against the idle bound; a
poll that never returns cannot be ended. An empty data frame is no progress, so a source of nothing but
empty frames ends at the idle bound, and its task yields meanwhile. The body is
polled, asked for its end and size, and destroyed under the tracing dispatcher
and request span of the handler that handed it over, on whichever task asks;
its completion event and the span's release stay with the request's
subscriber should the handler have switched subscribers before the hand-over:
the subscriber that owns the span the request's observer published, which is
its `batter.http` span or, where that was filtered out, the span current when
the observer began. Where there is no such span, or the observer has already
finished, it is the subscriber the request was admitted under while that
still exists, and the one current at the call otherwise. Once the request's
observer has finished, the library's own request records, kept or copied,
hold no subscriber strongly, and a body that has ended, which is when its
event is emitted, holds none (a holder that stops at `is_end_stream` or at
the declared length and keeps the body has not ended it); an application
extension that holds a span still keeps that span's subscriber. A layer that
copies another live request's records into a request's extensions gives its
body that request's span and subscriber, which is not supported. The body
holds the published span open until it
ends: span-close timing, such as an exported span's duration, then covers the
body, while `latency_ms` and the request's completion event still measure
response construction. Exactly one `HTTP response body finished` event
carries `request_id`, `bytes`, `duration_ms` and `body_outcome`: `completed`
and `dropped` at INFO; `failed`, `deadline_exceeded`, `idle_timeout`,
`cancelled` and `panicked` (a builder or stream that panicked, including in
destroying an empty frame it yielded, which Hyper never sees, a body whose
answer to Hyper's or the library's question about its end or size panicked,
or a handler that panicked after handing the body over) at WARN.

A transport can retain a data slice, clone a trailer or log a body error under
its own tracing subscriber. Uniquely mutable data keeps its allocation. The
adapter copies other data and all trailer values within the original frame
wait and checks the bounds between trailer values. Classify source errors
inside the producer while their concrete types are available. The transport
receives `response body ended: failed`.

The outcome follows from three things only: the length the response your
builder returns declares, read once at the hand-over; the bytes the source has
yielded, to whoever polled the body; and how the body ended. The declared
length is that response's `Content-Length`, counted only as plain digits,
repeated only with one value, else its body's exact size; a response that
carries no content (answering HEAD, a 2xx answer to CONNECT, or a 1xx, 204 or
304 status) declares none.

- `deadline_exceeded`, `idle_timeout`, `cancelled`: the library ended the
  body, at a bound or at forced cancellation, or refused its start; or its
  holder destroyed it, before its source's end and before it had yielded a
  declared length, if it declared one, after its scope was cancelled or its
  total bound had passed.
- `panicked`: as listed above.
- `failed`: the source returned an error, or reached its end short of the
  declared length, so your own response promised more than its source
  produced.
- `completed`: the source reached its end otherwise, by yielding it, by
  trailers (which end the body as it yields them, so a holder that polls on
  finds the end without the source being asked again) or by reporting it, when
  asked after an empty data frame, which ends the body at once, or when the
  body is destroyed; or the body was destroyed having yielded its declared
  length, where Hyper's HTTP/1 connection, in the cases exercised, stops
  polling without asking for the end.
- `dropped`: the body's holder destroyed it before any of those, its scope
  still live.

That is the whole rule, and it is the same through the in-process client and
on a server. The outcome is not, because whether and when a holder stops
polling and destroys the body is the holder's choice: in the HTTP/1 cases
exercised Hyper destroyed a body once it had taken from it the length it
framed the message by, where a holder that collects an in-process response polls on into
the source's end or a bound. Do not read an in-process outcome as what a served response reports.
Nor is the outcome a delivery receipt: it describes the body, and nothing in
it says what the transport wrote or the peer received. The library does not
predict Hyper's framing or its refusals.

Declare a length inside the builder, on the response it returns, for the
outcome to follow it. A `Content-Length` that a handler's tuple or a layer
adds after `into_streaming_response`, and a size the body reports only later,
can still change how Hyper frames the message but are not read, and the
outcome can then part from the message. These cases were exercised over
sockets with Hyper 1.11.1, each a GET over HTTP/1.1 answered 200; each is the
rule above applied to what that body declared and did:

| Built response | Source | Added afterwards | Peer reads | Outcome |
|---|---|---|---|---|
| no length, size unknown | yields 5 bytes, then ends once the peer has read them | `Content-Length: 10` | a 200 declaring 10 bytes, 5 of them, then the connection ends | `completed` |
| no length, size unknown | yields 5 bytes, then stays pending and never reports its end | `Content-Length: 5` | a complete 5-byte message | `dropped` |
| no length, size unknown at the hand-over and exact (5) afterwards | yields 5 bytes, then stays pending and never reports its end | nothing | a complete 5-byte message | `dropped` |
| `Content-Length: 10` | yields 5 bytes, then ends | nothing | at most a 200 declaring 10 bytes over fewer, before the connection ends | `failed` |
| `Content-Length: 10` | already at its end | nothing | a complete empty `content-length: 0` message | `failed` |

In the second and third rows Hyper destroyed the body once it had taken the
five bytes from it; whether they had reached the socket by then is not
observed. A holder that polls on changes the second: the same body collected
through the in-process client ends at its idle bound, `idle_timeout`. Hyper's
HTTP/2 connection was not exercised.

The outcome does not detect a head Hyper refuses to write. In the cases
exercised Hyper did not poll the body under such a head, which the test
sources count, and the body is judged by the same rule from what it declared
and what it had yielded before, to a handler or layer that polled it, if any.
Each was a GET over HTTP/1.1 whose body nobody had polled, and the peer
received none of the bodies:

| Built response | Source | Set afterwards | Peer reads | Outcome |
|---|---|---|---|---|
| 103, no length | pending | nothing | a 500 | `dropped` |
| 103, no length | empty, at its end | nothing | a 500 | `completed` |
| 200 with `Content-Length: 5` | empty, at its end | status 103 | a 500 | `failed` |
| 200 with `Content-Length: 0` before `Transfer-Encoding: chunked` | pending | nothing | nothing | `completed` |

Which other heads Hyper refuses is Hyper's to decide and is not predicted
here.

`dropped` is therefore what several different events leave behind: a peer that
went away, a body not yet at its end that Axum strips for a HEAD request on a
GET route, a body still pending and short of any declared length under a refused head, a
transport that stopped at a length the hand-over never saw, and a response
discarded because response construction ended without it. The request's own
completion event is unchanged, still measures response construction and, with
its method and status, tells some of those cases apart, but not a transport
that stopped at such a length from a peer that went away after the same bytes.

The library checks the scope's context before each poll, so its own bounds and
forced cancellation end the body as the library's truncation; a step's
`Interrupted` arm is reached only for a tighter deadline the stream set itself
with `scope.context().child(..)`. A stream meant to run indefinitely still
needs a total bound, of at most one year: reaching it truncates the body at
WARN, visibly except to an HTTP/1.0 peer given no declared length (above), so
end the stream yourself shortly before if its peer should see a clean close.
The completion
event is the only notification of a body's end; there is no application hook.

Limits: the bounds are observed only when the transport polls the body, so a
peer that stops reading is ended by the registered server's forced connection
close at shutdown and not by the budget; no write-stall timeout exists. An
upgraded connection is not a body. Axum's server also accepts HTTP/2 when
`hyper-util`'s `http2` feature is in the build; the outcome rules do not
depend on the protocol, but HTTP/2 serving is not exercised. Admission permits, such as a bulkhead's, are
not held for the body's lifetime. An unowned body still compiles: nothing
prevents moving the request's context into a plain `Body::from_stream`, because
`OperationContext` is deliberately `Clone`.

### Routers built by another router builder

A router built by another router builder, for example an OpenAPI router
converted with `Router::from`, discloses no route inventory, so it cannot be
declared through `GuardedRouter::route`. Admit it with
`GuardedRouter::from_router(router, RouteInventory::new(patterns)?)`, listing
every route pattern it should serve exactly as the router registered it. The
result is an ordinary `GuardedRouter`: it can form a named group or join the
default group, and `nest`, `merge`, `layer`, `route_layer` and `with_state`
carry the admitted router and its inventory along.

Awaited assembly checks the inventory before anything is served. For each
declared pattern it routes a path of that pattern through a library-owned
inspection copy of the router, whose every route, method fallback and fallback
only reports what matched, and returns
`BoundaryAssemblyError::RouteInventoryMismatch` unless the path reaches the
route registered with exactly that pattern. The same copy rejects any route of
the router, declared or not, that matches a probe path. Declared patterns take
part in the group overlap check and must not share a request path with the
other routes of their own group (`OverlappingRouteInventory`). No application
handler, fallback or middleware service is called or polled. Preparing the
inspection copy does run, once, the constructors of application layers that
Axum applies lazily to handlers, even when assembly is then rejected.

When serving, a request reaches the admitted router only if that router would
route it to a declared pattern; every other request is routed as though the
router were absent. An undeclared route therefore answers with the default
group's fallback, and the admitted router's own fallback never runs, so declare
fallbacks on the default `GuardedRouter`. Declared routes run inside their
group's policy with native Axum routing, path parameters and `MatchedPath`, and
each request still has one completion event. Only a request that no native
route matches consults an inspection copy, at the root fallback where it
carries no path captures, and only the copy of an admitted router with a
declared pattern matching its path: assembly indexes the declared patterns, so
that costs at most one inspection routing however many routers are admitted,
and none for a path no declared pattern matches. The default group's root and
nested fallbacks then answer the requests no admitted router serves. Assembly
prepares an admitted router, and when there are any the default group's
fallbacks, once, as a served router or an `InProcessClient` is prepared, so
their layers are built once and their state is shared by all of their requests.

```rust
use axum::Router;
use batter_axum::{GuardedRouter, RouteInventory, RouteInventoryError};

fn items(converted: Router) -> Result<GuardedRouter, RouteInventoryError> {
    // An OpenAPI document's paths are one source for the inventory; list
    // routes added without documentation too, or they stay unreachable.
    let inventory = RouteInventory::new(["/items", "/items/{id}"])?;
    Ok(GuardedRouter::from_router(converted, inventory))
}
```

### Private probe responses

A probe is mounted outside every route group, so a group's `BrowserPolicy`
never reaches it, and an unsupported method on a probe path is answered by the
probe's own method fallback before any renderer runs. A private administrative
surface that requires `no-store`, `nosniff` and a chosen referrer policy on
every response therefore selects
`with_probe_response_policy(PrivateResponsePolicy::…)`. The boundary installs
that policy around the probe routers during assembly, covering GET, HEAD and
the implicit `405`, so nothing has to be layered after assembly and the sealed
`AssembledHttp` still goes through registration.

The selection changes response headers only. Probe status, the readiness
decision, the rejection's `Allow` header, correlation, the single observation
and probes staying outside application admission are all unchanged, and it
applies to empty-body and rendered probes alike; a renderer may apply the same
policy itself without duplicating headers. It is opt-in and scoped to probes:
without it probe responses are unchanged, unmatched paths stay with the guarded
or rendered fallback, and guarded routes keep their group's policy.

### Application probe bodies and readiness conditions

`with_liveness` and `with_readiness` answer with empty bodies. When the
application documents its probe bodies, for example as OpenAPI JSON, use
`with_rendered_liveness(path, render)` and
`with_rendered_readiness(path, readiness, render)` instead of mounting probe
handlers beside the boundary. They take the same `ProbePath`, reserve it in the
same duplicate and guarded-route checks and mount the probe in the same place,
outside every group's admission and inside correlation and the observer. The
renderer receives the request metadata, including the generated
`CorrelationId`, and for readiness one fresh `ReadinessDecision`, and returns
the body and headers. After it returns, the boundary sets liveness to 200 and
removes any `HttpObservationLevel` override, so its completion keeps the
default INFO, and sets readiness to `readiness_status(decision)` and replaces
the `ReadinessDecision` and `HttpObservationLevel` extensions with the decision
and the policy's severity. A renderer therefore chooses what the probe says,
never whether the process is ready or how the completion event is logged.

All application renderers (probes, admission/interruption, browser rejection
and the metadata-only fallback) receive metadata without any of Batter's
private request records, which the rustdoc of `InProcessClient::request`
lists. Public correlation and application extensions remain available. If a
renderer redispatches cloned metadata through
an operational wrapper, that request gets its own correlation and completion;
its quota facts cannot replace the original request's facts.

Add application readiness requirements, such as held key leases, with
`ReadinessPolicy::with_condition(ReadinessCondition::new(name)?, check)`. The
check synchronously reads state the application already maintains; it is asked
only after the dependency is ready and before the final lifecycle read, and
while it returns `false` a decision that would be Ready becomes
`Unready(ReadinessUnreadyReason::Condition(name))`, rendered 503 and WARN by
default. It cannot make an unready lifecycle or dependency ready or replace its
reason. Renderers and checks run inside the probe request, which has no
response-construction deadline, so they must not block.

```rust
use axum::{
    Json,
    http::request::Parts,
    response::{IntoResponse, Response},
};
use batter_axum::{CorrelationId, ReadinessDecision};
use batter_core::readiness::ReadinessUnreadyReason;
use serde::Serialize;

#[derive(Serialize)]
struct ProbeBody {
    status: &'static str,
    request_id: Option<String>,
}

fn readiness_body(decision: ReadinessDecision, parts: &Parts) -> Response {
    let status = match decision {
        ReadinessDecision::Ready => "ready",
        ReadinessDecision::Unready(ReadinessUnreadyReason::Condition(condition)) => {
            condition.as_str()
        }
        ReadinessDecision::Unready(_) => "unavailable",
    };
    let request_id = parts.extensions.get::<CorrelationId>().map(|id| id.to_string());
    Json(ProbeBody { status, request_id }).into_response()
}

// HttpBoundary::new(policy)
//     .with_rendered_readiness(ProbePath::new("/ready")?, readiness, readiness_body)?
```

### Migrating manual compositions to route groups

Existing `HttpBoundary::new(RequestPolicy)` and `assemble(guarded)` calls keep
their meaning; route groups are additive.

- Replace per-handler Origin, Fetch Metadata or custom-marker checks with one
  `BrowserPolicy::with_mutation_checks` on the group that owns those routes, and
  move the rejection envelope into its renderer. Handlers no longer call
  `MutationPolicy::check`, and read the session cookie through
  `BrowserCredentials` instead of the request headers.
- Replace hand-written private-response middleware, or `private_response`
  layered around a route group, with `GroupPolicy::browser` and the chosen
  `PrivateResponsePolicy`. The boundary places the headers outside the group's
  admission, so admission and deadline rejections receive them too.
- Replace separately layered `low_level::request_admission` routers that differ only in
  their budget with one `RouteGroup` per `RequestPolicy`.
- Drop prose ordering rules such as "add admission before merging probes" or
  "keep exactly one HTTP observer": the boundary installs that order.
- Move a fallback from a named group into the default group, and split routes
  that two groups would share, including one path served with different
  methods, into a single group.

## Low-level composition and observation

Deliberately caller-ordered composition lives in `batter_axum::low_level`
(reachable as `batter::axum::low_level`), and nowhere else: the eleven helpers
`observe_http`, `request_admission`, `request_scope`, `operational_http`,
`operational_http_with_quota`, `readiness`, `liveness`,
`dependency_readiness`, `register_http`, `register_http_in` and
`register_http_with_connect_info_in` have no crate-root aliases, and neither
has `RouterClient`, the in-process transport over a caller-composed router,
nor `ForcedCloseIo`, the connection I/O type of every registered server.
Importing one from the root does not compile. Policy and value types, `AdmittedRequest`,
`CorrelationId`, `render_infrastructure_failure`, `readiness_status`,
`default_readiness_level`, the `browser` primitives and `quota_observation`
keep their existing supported paths, because the canonical path uses them too.

Choosing `low_level` means taking the ordering, placement and lifecycle
obligations each helper documents. A composition built there can put a probe
inside an admission gate, add a second observer, place correlation inside
admission so rejections lose their generated identity, or append routes that
bypass every layer; none of that is reachable through `HttpBoundary`.

For compositions the boundary cannot express, `low_level::request_admission`,
`low_level::observe_http` and `low_level::operational_http` remain available.
Admission records an `AdmittedRequest` only with `operational_http` outside it;
otherwise its handlers receive the sanitized rejection. `observe_http` requires
no lifecycle state and adds no deadline or operation context. `RequestPolicy`
keeps readiness and deadlines combined. The existing `low_level::request_scope`
remains the combined observation/admission compatibility entry point. Only the outermost observer
emits a completion event, so stacking observers cannot duplicate HTTP events.
Nested Batter middleware publishes retained adapter facts, including quota
facts, into that observer's shared private state in either operational/quota
wrapper order. A plain observer may sit outside `operational_http`, but
`request_scope`, admission, deadlines and other rejecting middleware must sit
inside it when all outcomes require generated correlation.

HTTP completion events default to WARN for 5xx responses and INFO otherwise.
Applications can select a different level by returning
`(axum::Extension(HttpObservationLevel(tracing::Level::INFO)), response)` or
inserting that value into `response.extensions_mut()`. Both observers honor the
response extension without changing status, outcome, fields or event count.
Request extensions and client headers do not configure severity. A dropped future
with no response retains WARN. The span remains INFO; subscriber filtering still
controls delivery of events at all levels.

Each completion event carries its own normalized method, route template, optional
status, outcome and latency. WARN/ERROR events retain these fields when INFO spans
are disabled. Application correlation carried by spans still requires those spans
to be enabled. The observer retains its HTTP span or the available application
span at first poll through execution and destruction. Later ambient request spans
cannot replace the completion event's parent. HTTP fields are only recorded into
the HTTP span, never the inherited application span. Per-layer filters can still
hide context in an individual sink. Formatters that show both span and event
fields may display the HTTP fields twice on the same completion line; there is
still one event.

Set overrides in handlers, failure renderers or middleware inside observation.
Middleware changing a response must retain, replace or remove the override to
match its own policy. Status-only probes retain default severity.
`ReadinessPolicy` selects INFO for Starting/Draining and WARN for Stopped,
unhealthy dependencies and unsatisfied application conditions while Ready. Their status remains 503 and outcome remains `server_error`, so
status/outcome alerts still need application-owned probe filtering.

Axum's `Router::layer` runs after routing and covers only routes/fallback already
assembled when applied. Routes appended later bypass it. A service wrapper
outside routing records `<unmatched>` because the matched route template is not
yet available. The [runnable example](../batter/examples/http_service.rs) uses
`HttpBoundary`; the [`observe_http` rustdoc](src/low_level.rs) demonstrates the
manual composition.

`with_failure_renderer` accepts application-controlled response mapping with a
snapshot of request parts. Establish trusted metadata outside the boundary.
Handlers should use the application's renderer for their own failures.

The deadline ends at response construction. A body that outlives its handler
gets its own bounds through `AdmittedRequest::into_streaming_response`;
WebSockets, client disconnect lifetime, authentication, proxy trust, and request
body limits need application policy. A joined server wrapper does not prove detached connection
tasks have stopped. Automatic observations omit raw error/request contents;
the application installs its tracing subscriber. A polled response future dropped
before completion emits `dropped` without a status, under its first-poll subscriber.
A never-polled future emits nothing. Dropping a body after response construction
does not produce another HTTP event.

Handler panics propagate through the middleware. An unwind before a response
emits one WARN `dropped` event without a status and cancels admitted operation
context. Batter does not convert the panic to a 500 or log its payload. Rust's
default panic hook remains separate and prints the payload unless the
application root installs `batter::redacting_panic_hook()` first, as the
facade's HTTP example does; that hook prints the handler's panic location only.

From the workspace root:

```sh
cargo test -p batter-axum --locked
cargo run -p batter --features axum --example http_service --locked
```

The facade-owned example binds `127.0.0.1:3000` by default and provides `/live`, `/ready`,
`/work`, and `/fail`. `BATTER_BIND`, `BATTER_REQUEST_TIMEOUT_MS` and
`BATTER_BULKHEAD_CAPACITY` configure its listener, deadline and concurrency.
`BATTER_ENV_FILE` may name one literal dotenv file; there is no default `.env`
search. SIGINT/SIGTERM initiate shutdown on Unix.

Version 0.0.1; Rust 1.100.0 minimum; the manifest targets crates.io. MIT licensed.

The HTTP composition example combines lifecycle readiness with a cached reader
from the foundation health monitor. Its simulated probe runs independently of
HTTP traffic; application probe and timing policy remain explicit.

## Opt-in operational composition

Use `low_level::operational_http` instead of an outer `observe_http` to generate a UUID, replace
incoming x-request-id and Tower/adapter identity extensions, observe once, and
replace the response ID header. Admitted handlers read it with
`AdmittedRequest::correlation_id` and propagate its string explicitly to nested
application metadata. It carries no authority.
The HTTP completion event has its own `request_id` even with all INFO spans
disabled, including on drop under another dispatch. Native nested tracing still
requires enabled spans; no tenant/principal or inbound trace context is inferred.

`RequestPolicy::with_infrastructure_json()` explicitly selects application/json
with `{code, message, request_id}`, fixed sanitized messages and no-store. The
request_id is a generated string or null if no typed correlation was installed;
headers are never fallback identity. Handlers may call
`render_infrastructure_failure(failure, Some(&id))` for the same infrastructure
envelope. Default Problem JSON and `with_failure_renderer` remain available;
the last renderer selection wins. Domain error mappings remain application-owned.

Mount `low_level::dependency_readiness::<E>` with `ReadinessPolicy::new(handle.status(), health)`
outside admission. Its response has an empty body and 200 only when lifecycle is
Ready, the latest read-only health snapshot is healthy and every application
condition added with `with_condition` is satisfied. The response extension
carries the foundation's `ReadinessDecision`: either Ready or Unready with a
Starting/Draining/Stopped, typed dependency-unready or named application-condition
reason. Healthy has no
dependency-unready representation. `readiness_status` exposes the adapter's
200/503 mapping and `default_readiness_level` exposes its INFO/WARN mapping;
`with_level` receives the valid decision and can delegate unmatched cases to that
default. Match `ReadinessUnreadyReason` from `batter_core::readiness` only inside an
unready decision. The old `ReadinessReason` name is deliberately absent from
both crates so stale response-extension lookups fail to compile even after an
import change. Decisions do no probe I/O and are point-in-time observations, not
atomic with future drain.

Inside a protected `Startup::protected` initializer, bind a native `TcpListener`, assemble the
guarded `GuardedRouter` through `HttpBoundary`, then call
`AssembledHttp::register_in(scope, "http", listener)`; return
`listener.local_addr()` read before registration as the initializer's typed output when
the root needs the bound address;
`low_level::register_http_in(scope, "http", listener, router)` accepts a plain
router for compositions outside the boundary. It acknowledges when
the registered task runs and delegates graceful drain to Axum. Registration
failure and abandoned startup release the listener. Native accept errors are
retried by Axum. Streaming bodies can outlive response deadlines, and so can a
peer that stops reading or never finishes its request head. The registered
server closes the I/O of every connection still open halfway through the cancel
allowance, after cancelled handlers have written their interruption responses,
and returns joined once every accepted connection's handler future and
response body is destroyed, so dependent cleanup runs only after them; a
destructor still running at the abort deadline gets the wrapper aborted and
cleanup skipped instead. That includes a connection
Hyper leaves waiting on its body alone, and the instant is recomputed when a
component moves the abort deadline earlier. With a zero cancel allowance, or
once a deadline moved earlier has already passed, the connections are not
closed: the wrapper is aborted instead and cleanup
remains conservatively skipped, as it is when a connection task never yields.
Upgraded connections are the application's and are not joined. The I/O
inside an HTTP/1 upgrade is the listener's wrapped in
`low_level::ForcedCloseIo`: code that recovers the socket by downcast names
`TokioIo<ForcedCloseIo<TcpStream>>` instead of `TokioIo<TcpStream>` and calls
`into_inner`, keeping the downcast's `read_buf` beside the socket: it holds
the bytes Hyper read past the upgrade request, which the upgraded protocol
starts with. Only reads and writes polled through the wrapper meet the forced
close. `into_inner` takes the connection out of it; an operation done on the
socket through `get_ref` bypasses it for that operation, while the connection
stays registered and its later reads and writes through the wrapper still
fail at the close, if one happens while the registered server is still
running. This recovery is HTTP/1 only: an HTTP/2 CONNECT upgrade is
one stream of a shared connection, holds no socket of its own, and the
downcast returns `Err` for it (read from Hyper's and hyper-util's sources;
HTTP/2 is not exercised).
`low_level::register_http(&mut Supervisor, ...)` keeps the direct
supervisor signature for the lower-level path. The
[forced-close tests](tests/operational/forced_close.rs) exercise both outcomes
with real sockets.

When authentication admission needs the direct TCP peer, replace the registration
call with `AssembledHttp::register_with_connect_info_in(scope, "http", listener)`,
or `low_level::register_http_with_connect_info_in(scope, "http", listener, router)`
for a plain router.
Middleware and handlers can then extract native `ConnectInfo<SocketAddr>`, including
the peer port, through Axum's make-service conversion. Behind a proxy this is the
proxy's socket address; forwarding headers do not select it. Authentication and
proxy trust remain application policy. The listener ownership and shutdown
contract is identical to `register_http_in`; existing plain registrations keep
their behavior. See the helper's rustdoc for a complete registration example.

## Sealed assembly and the in-process request client

`assemble` returns an `AssembledHttp` with exactly two outcomes. Register it for
protected serving, or consume it with `in_process()` into an opaque cloneable
`InProcessClient` whose `request(&self, Request<Body>) -> Response` dispatches
through this exact boundary. There is no third outcome: the router cannot be
recovered, so no layer or route can land outside the observer. Independent
compile-fail controls, one per escape, reject the removed `into_router`, a
route added to the assembly, a wrapping layer, an identity `Router` return,
handing either value to `axum::serve`, a `tower::Service<Request>`
implementation, an `Into<Router>`, `AsRef<Router>` or `Deref` implementation,
and reading the private router field; each relocated helper name has its own
control against a crate-root import.

The client prepares the router once, with the same `Router::with_state(())`
preparation pinned Axum 0.8.9 performs inside `into_make_service` and
`into_make_service_with_connect_info`, and clones that prepared router per
request; a layer wrapping a lazily built endpoint is therefore constructed once.
Make-service stays unexposed. A request is polled, and its future destroyed,
inside the caller's task under the boundary's existing dispatch and observation
ownership, with nothing spawned, so dropping a `request` future drops the
boundary's future as a dropped connection would. Requests may carry explicitly
inserted synthetic extensions, such as a chosen `ConnectInfo`; choosing them,
and their meaning, belongs to the caller. Axum's routing records are the
exception: the client cannot tell a hand-inserted `OriginalUri` from an
inherited one and refuses both.

The client accepts only an arrival-shaped request, whose extensions carry no
record that Axum routing writes and none of the adapter's own private request
records. Nothing is stripped or repaired.

Before the router, any layer or any handler is polled, it checks four public
Axum records: the path-parameter record that `RawPathParams` reads (any result
except its missing-parameters rejection, including an empty or invalid UTF-8
capture list), `MatchedPath`, `NestedPath` and `OriginalUri`. Every request a
`Router` dispatches gains `OriginalUri`, and every request it routes to a
route, a path fallback or a `nest_service` service also gains the
path-parameter record. These facts about the records Axum writes are verified
against Axum 0.8.9 only; later 0.8 releases, which the dependency requirement
admits, are unverified. A request built from a whole extension map cloned
inside an earlier dispatch is therefore refused whole. So is a live request
that another Axum router dispatched and a route, fallback or `nest_service`
closure hands on whole: it carries that router's records, and the client
cannot tell it from a reused map.

The client also checks every private request record the adapter's layers
write, which the rustdoc of `InProcessClient::request` lists. No other crate
can name them, so a request that carries one was already processed by a Batter
layer, or its map was copied from one, even when no routing record is left on
it. That includes a live request that a service behind
`low_level::observe_http`, `operational_http`, `operational_http_with_quota`
or `request_scope` hands to the client whole.

Rebuilding a request, as below, is in-process composition and does not make
the client a server: a router that rebuilds requests into the client and is
itself served still serves the boundary outside protected registration, which
is the supported serving path.

Public values are not refused. A `CorrelationId` copied by type is accepted,
and the boundary generates its own identity. A map captured behind
`low_level::request_admission` alone carries no private record: outside
`operational_http` that layer inserts only its public `OperationContext` and
`RequestInterruptionResponder`, which are accepted like any application
extension. The boundary's admission gives admitted routes fresh values, but
renderers still receive the arriving metadata: rendered probes and the
metadata-only fallback renderer, which run outside admission, and admission's
own failure and interruption renderers receive the earlier request's context
and responder (the interruption case is read from the code, not tested), and
a caller-composed router without admission hands that
context to its handlers.
The context is cancelled once the earlier request has finished (tracked as
`batter-nff2.1`).

The refusal is the sanitized `HttpFailure::Internal` response of
`render_infrastructure_failure` with no correlation identifier, carrying the
`InProcessRefusal` response extension, which has no public constructor, plus
one ERROR event with a fixed message and no request field. The marker is
`Copy`, so a handler can put one it read from an earlier refusal on its own
response; the client removes it from every response it dispatched, so a
returned response carries it only when that call refused the request. The
request never entered the boundary, so it has no completion event and no
`x-request-id` header. Its status and body are those of any sanitized internal
failure, so only the marker identifies a refusal.
Application extensions are accepted and reach handlers untouched, and so are
request settings an Axum layer outside the client wrote: a request handed on
whole from behind `DefaultBodyLimit` keeps that layer's body limit wherever no
layer inside the boundary sets its own, so an outer `disable()` removes Axum's
default limit for the boundary's extractors. A rebuilt request carries no such
setting, so an in-process result under an outer limit says nothing about how a
served request is limited.

```rust,ignore
// Before: the destination inherits the source's captures, matched path and
// observation state, so `Path` fails or reads the wrong captures.
let mut next = Request::builder().uri("/view/9").body(Body::empty())?;
*next.extensions_mut() = earlier.clone();

// After: a fresh request with each application extension copied by type.
let mut next = Request::builder().uri("/view/9").body(Body::empty())?;
if let Some(label) = earlier.get::<Label>() {
    next.extensions_mut().insert(label.clone());
}

// A handler of another router does the same with the request it received,
// instead of passing it to the client whole. Under `nest` or `nest_service`,
// `parts.uri` is the path below the mount; `OriginalUri` keeps the full one.
let (parts, body) = arrival.into_parts();
let mut next = Request::builder()
    .method(parts.method)
    .version(parts.version)
    .uri(parts.uri)
    .body(body)?;
*next.headers_mut() = parts.headers;
if let Some(label) = parts.extensions.get::<Label>() {
    next.extensions_mut().insert(label.clone());
}
// Copy every other extension the destination reads, such as a served outer
// router's `ConnectInfo<SocketAddr>` peer, the same way. An outer
// `DefaultBodyLimit` cannot be copied: set it on the boundary's own routes.
```

Without the refusal, pinned Axum 0.8.9 would treat inherited records as outer
router state: captures are appended to (`Path<u64>` answers 500), an inherited
invalid UTF-8 capture rejects a valid path with 400, the matched path and the
completion event's `route` gain the earlier pattern as a prefix, and inherited
Batter state suppresses the destination's request span and completion event.
Axum keeps the path-parameter and nested matched-path records private and
`http` 1.5.0 `Extensions` cannot be iterated or filtered, so no supported API
resets routing state while keeping unknown application extensions; the check
is rechecked whenever either pin changes.

The check lives in `low_level::RouterClient`, the in-process transport over a
caller-composed router, and `InProcessClient` delegates to it. A composition
that `HttpBoundary` cannot express, such as Runlimit's authenticated quota
assembly, gets the same one-time preparation, entry refusal, `InProcessRefusal`
marker and marker removal by holding a `RouterClient`; `batter_runlimit::http::TestClient`
does. `RouterClient` establishes nothing about the router it dispatches, has no
crate-root alias and cannot become an `InProcessClient`, so it never stands in
for the protected client.

An in-process response establishes response construction only. It is not
evidence of serving, an accepted connection, a listener, a TLS handshake, a
remote peer, body streaming or a stopped detached descendant; keep real socket
tests for those. The boundary installs the plain observer, which allocates no
quota record, so a boundary request carries no quota writer at all; a
composition that needs an outer quota wrapper belongs entirely in `low_level`,
as Runlimit's protected assembly does.
