# References: Outbound HTTP transport

[Reference index](../references.md) · [Documentation index](../README.md)

These source checks support current contracts. Each record names the
version and date actually inspected; it is not a new dependency audit.
Re-check the resolved dependency before changing an integration.

## Reqwest consolidation, 2026-11-04

`batter-7oob` migrates the OTLP adapter and reference provider from reqwest
0.12.28 to 0.13.5; Cargo now resolves one reqwest version. OpenTelemetry remains
on the bridge-compatible 0.31 line. The implementation was checked against the
downloaded reqwest 0.13.5 and rustls 0.23.46 sources and the pinned
[ClientBuilder documentation](https://docs.rs/reqwest/0.13.5/reqwest/struct.ClientBuilder.html).

- `rustls-no-provider` requires a provider unless a preconfigured TLS backend
  is supplied. Both clients pass `tls_backend_preconfigured` an explicit ring
  configuration with TLS 1.2/1.3 and WebPKI roots (updated to 1.0.11). They do
  not use the platform verifier or install/read the global provider. The
  reqwest/rustls release lines must remain compatible: reqwest downcasts the
  configuration and rejects an unknown backend type at construction.
  Unrelated plain reqwest builders with only `rustls-no-provider` still require
  application-owned provider setup. That upstream constructor policy cannot be
  enforced by these private clients; their builders never rely on it.
- Their shipped 0.12 manifests did not enable HTTP/2 or decompression. Both
  now explicitly pin HTTP/1.1 in ALPN and the builder, and disable gzip, Brotli,
  deflate and zstd. This also prevents feature unification with the outbound
  package's dev dependencies from changing response bytes after consolidation.
  Previously, consumer features could enable those behaviors; they no longer
  change these private client profiles.
- The OTLP client retains `retry::never`; the reference provider now sets it
  explicitly too. With HTTP/2 compiled and forced in a test, the native default
  sends three attempts after `REFUSED_STREAM`, versus one with each production
  retry policy. Redirects and proxy discovery remain disabled. Connect/body
  error classification and application-owned replay decisions remain unchanged;
  the 0.13.5 `is_connect` source review in the next section applies to all three
  clients, superseding the historical 0.12 review for these two.
- New shared loopback regressions reject a self-signed certificate over TLS
  1.2 and 1.3, then complete a handshake using a separately trusting control;
  inspect the actual ClientHello ALPN; and assert no global provider appears.
  With gzip compiled, actual client response bytes stay encoded while an
  explicitly enabled control decodes them. These check the builder passed to
  reqwest, not just a standalone rustls configuration.

No public signatures or persisted formats change. The fixed profiles enforce
provider ownership and response-byte/replay policy internally; applications
cannot substitute a builder into these paths. Public-CA acceptance, the live
reference PostgreSQL effect suite and hosted CI are not established by these
loopback tests. `bash scripts/verify.sh` passed on macOS arm64 / Rust 1.98.1:
formatting, file budgets, all four Clippy configurations, all six matrix parts,
rustdoc and all HTTP smoke profiles. `cargo outdated -R --offline` now lists
only the bridge-constrained OpenTelemetry packages, with no obsolete reqwest
feature warnings. This follow-up did not run Linux or the ignored reference live
effect suite. Verification is recorded in `batter-7oob`.

## Owned outbound HTTP/1 connections, 2026-11-04

`batter-u387` removes reqwest from the leaf's normal dependency graph. Cargo
resolves hyper 1.11.1, hyper-util 0.1.20, Tokio 1.54.1, tokio-rustls 0.26.6,
rustls 0.23.46, rustls-platform-verifier 0.7.1 and http-body-util 0.1.5.
The exact downloaded registry sources were inspected; the web renderer could
not retrieve the pinned documentation URLs.

- [hyper HTTP/1 handshake](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/fn.handshake.html)
  returns a SendRequest and a Connection. In `src/client/conn/http1.rs`,
  handshake constructs these without spawning a task. Connection must be
  polled by its owner; Batter polls it alongside the response/body receiver.
- [SendRequest::send_request](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.SendRequest.html#method.send_request)
  synchronously calls dispatch.send before returning the response future. Its
  documented request contract requires Host and sends the URI as supplied.
  Batter builds Host and an origin-form path/query at preparation. The final
  gate directly precedes this synchronous handoff.
- [Connection](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.Connection.html)
  performs HTTP/1 I/O when polled. `src/proto/h1/dispatch.rs` polls reading,
  writing and flushing inside its loop. Batter owns this driver and never
  spawns it. Read-side progress after expiry is permitted only through I/O
  wrappers that block new writes/flushes; unsent proof is based on no handoff,
  not on a hyper error kind or the driver's internal loop order.
- [TokioIo](https://docs.rs/hyper-util/0.1.20/hyper_util/rt/struct.TokioIo.html)
  adapts Tokio read/write traits to hyper. Only hyper-util's tokio feature is
  required by the leaf. The legacy client/pool code is not invoked.
- [TlsConnector::connect](https://docs.rs/tokio-rustls/0.26.6/tokio_rustls/struct.TlsConnector.html#method.connect)
  returns a handshake future over the supplied stream and uses the supplied
  Arc<ClientConfig>. `src/common/mod.rs` can write TLS records while servicing
  a read, including an alert after packet processing fails. Therefore Batter
  guards TCP below TLS as well as plaintext writes above it. No detached TLS
  writer is created by this path.
- [Incoming](https://docs.rs/hyper/1.11.1/hyper/body/struct.Incoming.html) exposes
  framed response data and a body size hint. Batter uses its exact size hint,
  rather than a raw Content-Length header, so HEAD/bodyless replies remain
  empty even when the header describes a representation. BodyExt::frame reads
  data/trailers; trailers are consumed without becoming message-body bytes.
- Tokio's [TcpStream::connect](https://docs.rs/tokio/1.54.1/tokio/net/struct.TcpStream.html#method.connect)
  awaits resolved addresses serially (`src/net/tcp/stream.rs:121-137`). The
  earlier reqwest 0.13.5 connector used hyper-util's
  [300 ms family fallback](https://docs.rs/hyper-util/0.1.20/hyper_util/client/legacy/connect/struct.HttpConnector.html#method.set_happy_eyeballs_timeout)
  and [shared address timeouts](https://docs.rs/hyper-util/0.1.20/hyper_util/client/legacy/connect/struct.HttpConnector.html#method.set_connect_timeout).
  `batter-4p4a` therefore resolves through Tokio's
  [lookup_host](https://docs.rs/tokio/1.54.1/tokio/net/fn.lookup_host.html) and
  runs its own bounded TCP candidate futures. The other family starts after
  at most 300 ms or half the remaining setup budget; each family's remaining
  addresses share its remaining time. Losing candidates drop before TLS/HTTP.
  DNS can use blocking work, but it owns no HTTP request or connection writer.
- reqwest 0.13.5 `src/async_impl/client.rs:284-285` supplies default
  `Accept: */*`. The direct request assembler preserves it only when the caller
  supplied no Accept. The omission has equivalent negotiation meaning under
  [RFC 9110 section 12.4.1](https://httpwg.org/specs/rfc9110.html#section-12.4.1),
  but preserving the previous wire shape avoids an unrelated policy change.

The TLS failure-path test calls the production TLS assembly and HTTP driver
over controlled raw I/O. It leaves encrypted HTTP records buffered, then
injects an invalid TLS record while the writer becomes writable. Exact
tokio-rustls 0.26.6 `common/mod.rs:109-115` calls write_io on a packet-processing
error; rustls 0.23.46 `common_state.rs:633-644` queues its alert without clearing
pending records, and `conn.rs:812-813` drains that queue. Temporarily removing
the raw guard made the regression fail with request ciphertext written after
expiry. A second ablation removed the direct setup clock recheck and made the
late-ready setup test dispatch instead of returning an unsent timeout. Both
protections were restored and the unit suite passed. These focused Linux
experiments belong to `batter-4p4a`; they do not establish live dual-stack routing
or new macOS evidence.

TLS construction retains explicit ring, TLS 1.3/1.2, http/1.1 ALPN, the platform
verifier for HTTPS and empty roots for loopback. The earlier verifier/rustls
source observations below still apply: macOS verification may block a poll,
Linux roots follow SSL_CERT_FILE/SSL_CERT_DIR, and verifier/rustls logs can
contain certificate/destination identities. reqwest and legacy hyper-util
pool/destination logs no longer arise from this transport path. The
application still owns logger filtering and any default provider needed by
other dependencies. These are source observations, not claims of new macOS
execution. Exact performed verification is recorded in `batter-u387` and
the panel follow-up `batter-4p4a`.

## Public HTTPS address policy (2026-11-05)

The conservative exclusions were checked against the IANA
[IPv4 special-purpose registry](https://www.iana.org/assignments/iana-ipv4-special-registry/)
and [IPv6 special-purpose registry](https://www.iana.org/assignments/iana-ipv6-special-registry/).
The implementation also excludes globally reachable special-use ranges,
including AS112 192.31.196.0/24, 192.175.48.0/24 and 2620:4f:8000::/48, and
AMT 192.52.193.0/24. Literal boundary tests cover the first/last excluded
addresses and their permitted neighbors; dialer tests cover these blocks in
mixed and wholly disallowed answers. The registry does not guarantee routing
in a local network;
the API makes no such claim. Enforcement uses the inspected Tokio lookup
result directly, followed by the existing bounded dialer, with no second DNS
lookup. Literal and real localhost tests cover refusal before TCP; mixed-answer
tests observe dialer calls rather than issuing traffic to public addresses.

## Outbound response-body storage (2026-11-09)

`batter-53nf` replaces the body read's growing `Vec` with a fixed zeroizing
buffer. Cargo resolves bytes 1.12.1 and zeroize 1.9.1, and the exact downloaded
registry sources were inspected; these are source observations.

- [Bytes::from_owner](https://docs.rs/bytes/1.12.1/bytes/struct.Bytes.html#method.from_owner)
  moves the owner into a reference-counted `Owned<T>` (`src/bytes.rs:254-290`).
  `owned_clone` only increments that count (`:1114`), and clones, slices and
  splits keep the owner. `owned_drop_impl` decrements with `Release`, and only the
  last release takes an `Acquire` load and drops `Box<Owned<T>>` (`:1144-1160`).
  The destructor therefore runs once, after every other view is finished.
- `owned_is_unique` is always false (`:1140`), so `try_into_mut` returns `Err`.
  `owned_to_vec` deep-copies with `to_vec` and then releases its share (`:1129`),
  and `owned_to_mut` goes through it (`:1136`). Upstream documents that conversion
  to `BytesMut` always creates a deep copy. A sole handle of a body built by
  `Bytes::from(Vec)` is unique (`promotable_is_unique`, `:1306-1316`), so it could
  be reclaimed without a copy; that no longer happens.
- [`Zeroize for [Z]`](https://docs.rs/zeroize/1.9.1/zeroize/trait.Zeroize.html)
  writes the default value through `ptr::write_volatile` for every element
  (`src/lib.rs:452-467`, `:749-765`). Its `Vec` implementation is documented as
  best effort because it cannot reach storage released by earlier reallocations
  (`:512-533`), which is why the buffer does not grow a `Vec`. The `Zeroize for
  [Z]` used here needs no `alloc` feature; this package disables default features.
- [Incoming](https://docs.rs/hyper/1.11.1/hyper/body/struct.Incoming.html) frames
  are hyper-owned `Bytes` that `read_mem` splits from its read buffer
  (`src/proto/h1/io.rs:354-362`); the length, chunked and close-delimited decoders
  return them as frames (`src/proto/h1/decode.rs:151-170`, `:476-504`, `:224-236`).
  The package copies them out and cannot wipe that storage.

Each protection was removed in turn and the private tests were rerun on Linux:
the destructor's wipe (removed, limited to half the written bytes, and limited to
the written bytes), the destructor on replaced allocations, `Bytes::from_owner`
(copied out, then leaked), the growth ceiling, the absence of eager limit
allocation, the preallocation cap and, one at a time, the size-limit, transport,
cancellation and deadline paths. Each of the thirteen ablations failed the
matching tests, and all passed once restored.

In one release-build measurement on Linux x86-64, `zeroize` took 0.26 ms for
1 MiB, 2.1 ms for 8 MiB and 18 ms for 64 MiB, against 0.36 ms, 4.2 ms and 38 ms for
copying the same sizes into fresh zeroed memory. One growth step pays both for
its old allocation, so the largest steps can exceed `RESERVE`. A protected final
shrink would have paid both again in the exchange's last poll, which is why a
completed body keeps the allocation it grew into. Execution details and platform
limits are recorded in `batter-53nf`.


## Outbound decision gate (2026-11-30)

`batter-0naj.1` asks an application decision between connection setup and
`send_request`. Cargo resolves hyper 1.11.1, hyper-util 0.1.20, want 0.3.1,
Tokio 1.54.1, tokio-util 0.7.19 and tokio-rustls 0.26.6. The exact downloaded
registry sources were inspected; the docs.rs links name the same items. These
are source observations.

- [SendRequest::is_closed](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.SendRequest.html#method.is_closed)
  (`src/client/conn/http1.rs`) calls `dispatch::Sender::is_closed`, which is
  want's `Giver::is_canceled` (`src/client/dispatch.rs`). It turns true only
  when the connection's request receiver is closed or dropped.
  `Client::recv_msg` closes it on a connection error with no request in flight
  (`src/proto/h1/dispatch.rs:723-747`), dropping the `Connection` drops it,
  and want 0.3.1's `Taker::cancel` and `Drop` set the closed state
  (`src/lib.rs`). For the connection the exchange holds, which has never
  carried a request, a peer close and unsolicited bytes are both connection
  errors (next bullet), so `is_closed` turns true in the same dispatcher poll
  in which the `Connection` future completes with `Err`; an independent review
  observed exactly that, before and after an idle poll. `is_closed` therefore
  reports nothing earlier than the exchange's own observation. The exchange
  still records "the connection ended" from that observation, the owned fact
  that the `Connection` future completed, so its evidence does not depend on
  hyper's channel state, and it uses neither `is_closed` nor `poll_ready`.
- [poll_ready](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.SendRequest.html#method.poll_ready)
  (`src/client/conn/http1.rs:164`) and `ready` (`:173`) report want's
  `poll_want`: ready once the dispatcher has polled for a request, an error
  after the receiver closed. `is_ready` (`:184`) returns a `bool` from want
  0.3.1's `is_wanting` (`src/lib.rs:262`), which is `false` once closed, not an
  error. The first `send_request` is accepted without readiness
  (`Sender::can_send`, `buffered_once`).
- [send_request](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.SendRequest.html#method.send_request)
  queues the request on an unbounded channel synchronously. On a closed channel
  it drops the request and returns only a canceled "connection was not ready"
  error (`src/client/conn/http1.rs:242-245`), so the caller cannot recover the
  request. [try_send_request](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.SendRequest.html#method.try_send_request)
  instead returns it inside `TrySendError` (`:272-278`). Neither readiness nor
  either error is used as unsent proof: only the exchange's own record that it
  never called `send_request` is.
- Polling a [Connection](https://docs.rs/hyper/1.11.1/hyper/client/conn/http1/struct.Connection.html)
  with no request queued runs `Dispatcher::poll_loop`. The client's
  `can_read_head` is false while nothing was written, so
  `poll_read_keep_alive` runs `require_empty_read` (`src/proto/h1/conn.rs:454-485`),
  which reads from the transport. Any byte is an unexpected-message error, and
  end of stream on a connection that never carried a request is an
  incomplete-message error, because its keep-alive state starts busy. Either
  goes through `poll_catch` (`src/proto/h1/dispatch.rs:123-141`) to
  `Client::recv_msg`, which closes the request receiver, and the connection
  future completes with `Err`; no shutdown is written on that path. A pending
  read sets the buffer's read-blocked flag, so `Conn::maybe_notify`
  (`conn.rs:517-562`) does not read again in the same loop. `poll_write` asks
  the request receiver, finds nothing and writes no head, and `poll_flush`
  calls the transport's flush with an empty buffer. Every write goes through
  the gated transport. With real TLS 1.2 and 1.3 peers, an independent review
  saw no ciphertext written while the exchange polled the idle connection,
  including after a `close_notify`. The suite's `transport/tls_decision_tests.rs`
  now pins the outcomes: a session ticket read while deciding leaves the
  connection running, and a `close_notify` with TCP open ends it.
- Which ends the exchange's idle read returns is Tokio's behaviour, recorded
  here once; the other documents state only the property and point here. An
  end is a peer close (a TLS `close_notify` included), bytes sent before any
  request, or a connection failure. An end that the exchange's own idle read
  returned before the verdict yields `AllowedUnsent(ConnectionEnded)` with no
  request bytes at the peer; a refusal in the same situation is `Refused`.
  Tokio 1.54.1's `TcpStream::poll_read` goes through `PollEvented::poll_read`
  (`src/io/poll_evented.rs:161-172`) to `Registration::poll_read_ready`
  (`src/runtime/io/registration.rs:120`). Its `poll_ready` (`:155-170`) calls
  `trace::trace_leaf` (`:160`) and then `coop::poll_proceed` (`:162`), and only
  then reads the readiness the I/O driver has recorded. `DuplexStream` reads,
  which the private tests use, make the same two checks
  (`src/io/util/mem.rs:402-403`). For one exchange poll:
  - readiness recorded before the poll began is read by its idle read, unless
    one of the two checks returns `Pending` first;
  - readiness recorded while the poll runs, which another worker of a
    multi-thread runtime can do, is read only if it comes before the idle read
    checks it;
  - readiness recorded after that read is not read before the handoff,
    because no other read precedes it.

  A stop that is ready when an allow verdict arrives outranks the end: the
  outcome is then `AllowedUnsent` with the stop's reason. An allow verdict
  that arrives with no stop ready while the connection is still running is
  handed off: `Handed` with `Unknown`, or `Responded` when bytes the peer sent early
  are read as the response. Every unsent return precedes `send_request`, so a missed end never
  produces an unsent claim. Over TLS, tokio-rustls returns end of stream for a
  `close_notify` although TCP stays open. A post-handshake record without
  plaintext, such as a session ticket, does not by itself end the session.
  tokio-rustls keeps reading while the session wants input
  (`src/common/mod.rs:197-210`) and then returns what is buffered (`:212`). A
  ticket alone therefore leaves the read `Pending` and the connection running,
  while a ticket followed by a `close_notify` in the same read is stored and
  then returns end of stream.

  The idle poll can also see the connection fail without its read returning
  an end. Hyper's `poll_loop` flushes the transport on every iteration
  (`src/proto/h1/dispatch.rs:173-175`; `io.rs:274-275` flushes even an empty
  write buffer). rustls 0.23.46 queues a warning alert in reply to a TLS 1.2
  renegotiation request (`src/common_state.rs:203-214`), and tokio-rustls
  0.26.6's `poll_flush` returns a failed write of it
  (`src/common/mod.rs:351-356`). So a peer that sends such a request and then
  resets ends the connection future in a poll whose read returned `Pending`.
  An allow verdict is then `AllowedUnsent(ConnectionEnded)`; nothing was handed
  off, so the claim is true. "Still running" therefore means the connection
  future has not finished. That future is the exchange's own record, which
  `decide_on` checks.

  A spent cooperative budget makes `poll_proceed` return `Pending` without
  looking at readiness, and other work in the same task can spend the budget
  before the exchange is polled. The exchange owns that case: after the idle
  read, while the connection runs, the gate is open and
  `tokio::task::coop::has_budget_remaining()` is false, it returns `Pending`
  through `coop::poll_proceed` instead of asking the decision. That spends no
  budget and arranges another poll, whose fresh budget lets the read look.
  Where that wake lands depends on the scheduler context.
  `poll_proceed` registers it through `context::defer`
  (`src/task/coop/mod.rs:396-398`), which defers the wake when a scheduler
  context is set and wakes at once when none is (`src/runtime/context.rs:173-183`).

  - A spawned task has that context on either scheduler.
  - A current-thread `block_on` root that owns the scheduler core is polled
    under `set_scheduler` (`src/runtime/scheduler/current_thread/mod.rs:906`)
    with a budget (`:830`). Its `park` wakes the deferred list after driving
    I/O (`:465-473`).
  - The root future of a multi-thread `Runtime::block_on`, or of a
    current-thread one while another thread holds the core (`:211-222`), is
    polled on the calling thread with a budget (`src/runtime/park.rs:376`) but
    no scheduler context, so it is woken at once. Its next poll can come before
    any I/O driver has processed new readiness.

  The exchange needs only another poll, and nothing here assumes the order.
  With the gate stopped no handoff can follow, so
  the decision is asked as usual even without budget; the stop is then
  reported, and it outranks an end anyway, because the gate is checked before
  the connection-ended check. Once the connection future has finished, no read
  is needed.

  The other check is Tokio's unstable task-dump tracing. Inside a dump's trace
  poll (`src/runtime/task/trace/mod.rs:299-328`; dumps poll each idle task
  through `Trace::capture`, `:459`), `trace_leaf` returns `Pending` even with
  budget left. That code exists only with `--cfg tokio_unstable`, the
  `taskdump` feature, `rt`, Linux and four architectures
  (`src/macros/cfg.rs:530-544`); everywhere else `trace_leaf` is a ready no-op
  (`src/lib.rs:630-640`). A poll that Tokio's unstable task-dump tracing makes
  can skip the idle read; a ready Allow is then handed off, and the outcome is
  `Handed` (`Unknown` or `Responded`), never an unsent claim. This repository
  does not build or test with `tokio_unstable`.

  An independent review removed the 100 ms pause from the checked-in peer-end
  test. 232 of 300 current-thread runs then handed the request off and read
  the peer's early answer as `handed.responded`, and a peer that sent FIN and
  kept reading got the request in 96 of 100 runs. With a 20 ms pause before
  the verdict, all 100 runs were `allowed_unsent.connection_ended`. No outcome
  claimed unsent with request bytes at the peer. A pause is not an
  observation, so that test was replaced by the private socket tests. They
  release the decision only after the client's own read has returned the end.

  A synchronous socket check after the verdict was assessed and not added:
  - without `unsafe` it needs a second, duplicated file descriptor per
    exchange;
  - under TLS it could treat only an end with nothing buffered ahead of it as
    ended, because post-handshake records such as session tickets are
    legitimate readable bytes;
  - it would still leave the window after the check.

  Reading the idle connection outside the budget was assessed and not adopted
  either. tokio-rustls 0.26.6's `poll_fill_buf` (`src/common/mod.rs:191-210`)
  loops `read_io` while the session wants to read and relies on the budget to
  end that loop, so an unconstrained idle read would let a peer keep the
  exchange's poll busy.

  Tokio's `coop` API is available here: hyper-util 0.1.20's `tokio` feature,
  which this package selects, enables `tokio/rt` (its `Cargo.toml`, line 110),
  and the package also names `rt` itself for the calls above. An earlier
  version of this record said the package did not enable `rt`; that was wrong.
- Tokio's `Sleep::poll` (`src/time/sleep.rs:402`) calls `coop::poll_proceed`
  before it reads or re-registers its timer entry. With the task's budget
  spent, an elapsed `Sleep` therefore returns `Pending` without registering the
  current waker. `poll_proceed` instead defers that waker with the scheduler
  (`src/task/coop/mod.rs:396-398`), and the timer entry keeps whatever waker an
  earlier poll registered.

  A pending decision that spends the whole budget of every poll, such as a
  loop over an always-ready channel, would keep the exchange alive past its
  deadline. Tokio's own `Timeout` handles that case by polling its delay
  unconstrained when the inner future spent the budget
  (`src/time/timeout.rs:229-250`). The exchange instead does this while the
  decision is pending:
  - it polls the cancellation future and the timer only so that another poll
    is arranged, through the timer's registration or the scheduler's deferred
    wake;
  - it then reads cancellation and the clock through its gate, which no
    budget can hide and which decides.

  A stop that arrives while they are polled, a token cancelled on another
  thread or a deadline passing, is therefore still seen in that poll.
- Tokio's `select!` begins every poll with `poll_budget_available`
  (`src/macros/select.rs:667`) and returns `Pending`, polling no branch, once
  the task's budget is spent. The setup wait is such a `select!`, so a task
  that never leaves the exchange budget would keep a stalled setup past
  cancellation and both deadlines. The decided path therefore reads
  cancellation, the exchange deadline and the connect deadline directly
  before every poll of its setup wait, keeping the setup I/O cooperative. Plain
  `send` and `send_in`, and both paths after the handoff, keep `send`'s waits,
  which observe their stops only in polls that have budget; that limit is
  documented rather than changed here. tokio-util's `CancellationToken`
  waits on Tokio's `Notified`, and `src/sync/notify.rs` has no budget check,
  so only the timer was affected by the budget in practice.

The private decision tests drive the production gate, guarded writer and
driver over controlled I/O, which delivers a peer's end at once. Removing, in
turn, the connection-first poll order, the idle-connection driving, the
completed-decision precedence over a stop, cancellation's precedence over the
timer, the post-verdict gate check, the post-verdict connection-ended check
and the order of those two checks each failed the matching test; with the
ended check removed, the outcome came from hyper's "connection was not ready"
path, which is why that path is not evidence. Invoking the decision before
setup failed the integration tests for a refused connection and a stalled TLS
handshake; leaving the decision's child scope uncancelled failed the scope
tests; and replacing the context form's cancellation probe with one that never
reports cancellation failed the test of an allow verdict returned after
observed cancellation. All were restored. These runs were local on macOS arm64
and are recorded in `batter-0naj.1`.

The first panel review round then found four ownership gaps, each repaired
and mutation-checked on the repaired tree (local macOS arm64, recorded in
`batter-0naj.1`). Removing the pending decision's gate read failed the test of
a decision that spends the whole cooperative budget of every poll, whose
deadline the timer alone no longer reported. Dropping the completed decision
future, or its scope, before the post-verdict gate failed the test whose
cleanup moves the paused clock past the deadline. Keeping the scope until the
response was classified failed the integration test that reads a kept child
context while the peer holds its reply. Removing `send_decided_in`'s early
cancellation guard failed the test at the lowest representable deadline,
where the reserve cannot be subtracted. In the setup composition, losing the
stop reason or the setup failure in `into_not_asked`, or invoking the decision
after a setup failure, failed the paused-clock setup tests, and deriving
`Clone` for `Undecided` made its `compile_fail` doctest compile. The earlier
guards were re-run on the repaired tree: the connection-first order, the idle
driving, completed-decision precedence, the gate's cancellation-before-clock
order, both post-verdict checks and their order, the scope's cancellation and
the context form's cancellation probe each still failed their tests.

The second round found one more unpinned guard. Deleting the decision
phase's poll of the cancellation future left every crate test passing, because
the private cancellation futures register no waker and the loopback tests are
woken by other registrations. The test now parks an exchange on a decision
that registers no waker, polls it with a counting waker and requires
cancellation to wake it before any clock movement and end it as
`undecided.cancelled`; with the poll deleted it fails (local macOS arm64,
recorded in `batter-0naj.1`).

The terminal review (Codex) found that the first round had only narrowed the
documentation of the spent-budget case, which the frozen criterion does not
allow, and that the decision future was destroyed before its scope ended. The
third round repaired both in the decision phase, as described above, and
added tests; each of these mutations, run alone and restored, failed its test
(local macOS arm64, recorded in `batter-0naj.1`):

- deleting the budget deferral: the spent-budget peer-end test, which now
  requires `AllowedUnsent(ConnectionEnded)`;
- deleting the deferral's own stop read: the test of an exchange only ever
  polled without budget, which must still stop at its deadline;
- binding the scope before the decision, so the decision future is destroyed
  first: the private teardown tests and the two context-form tests whose
  decision destructor reports its scope's state;
- ending the scope between the post-verdict checks and `send_request`: the
  test that counts the wake with which queuing the request reaches the
  connection's receiver (hyper 1.11.1 queues through Tokio's unbounded
  channel, whose send wakes the waiting receiver);
- discarding a cancellation that becomes ready after the gate's read: the
  same-poll race test; deleting that poll fails it and the wakeup test.

The gate read after a pending decision and the scope's cancellation still
failed their tests on that tree. The next review found that this first
deferral read the stops before asking even when the gate had stopped, so a
decision ready in that poll was reported `Undecided`; the deferral now yields
only while the gate is open. With the round-3 early return restored, the
spent-budget same-poll test fails for both stops and both verdicts, and
without the gate condition the deferral never ends at a stop, failing that
test and the deadline test of a task without budget. The second terminal
review (Codex) then found the budget gap in two more waits and two unpinned
deferral details. In round 6 the decided setup wait reads its stops directly,
and the decision phase polls its stop sources for their wakers before the
gate read decides. Each of these mutations, run alone and restored, failed its
test (local macOS arm64, recorded in `batter-0naj.1`): removing the setup
wait's gate read or connect-deadline read, or reading the connect deadline
first (the zero-budget setup test); awaiting setup without the direct reads
(the starved-setup integration test, by its five-second bound); removing the
gate read after the stop sources (the deadline-passing, budget-spending and
cancellation-race tests); not polling the timer or the cancellation future
(the two wakeup tests); checking the budget before the idle read (the test
whose read spends the budget on records); and dropping the deferral's Running
condition (the test whose end was read before the budget ran out). The
stalled-TLS cancellation tests now keep
every byte the connection carried and require exactly one ClientHello in whole
handshake records, and a fixture test shows that check rejecting a request
after the hello, another record type, a second message and a cut record.

The third terminal review (Codex) found that a poll traced by Tokio's task
dump skips the idle read with budget left, that the failed-handshake test
read only its first chunk, that the documentation gave a fixed outcome for an
end recorded while the verdict's poll runs and overstated the zero-budget
deferral, and that no decided test covered a TLS control record or a
`close_notify`. Round 7 made the deferral pass `consume_budget`.

The next terminal review found two problems with that:
- the call spent the last budget unit, so a decision that already held Allow
  on a Tokio oneshot, which checks the budget before its value
  (`src/sync/oneshot.rs:1318-1320`), starved until the deadline; a temporary
  test reproduced it with 0 request bytes at the peer;
- its task-dump half could have no failing test without `tokio_unstable`.

It also found request-marker assertions lost in the whole-stream TLS checks,
TLS fixtures that a split hello or a fragmented record could desynchronise,
and two wording gaps. Under a coordinator decision recorded in `batter-0naj.1`
(owner informed, reversible), the peer-end property is now bounded to the end
the exchange's own idle read returned before the verdict. Round 8 restored the
budget-only deferral of rounds 3 to 6 and removed the task-dump half. It
rewrote the TLS decision tests against a hand-driven server and restored the
marker checks.

Each of these round-8 mutations, run alone and restored, failed its test
(local macOS arm64, recorded in `batter-0naj.1`):

| Mutation | Failing tests |
| --- | --- |
| Removing the deferral | the spent-budget and read-spends-the-budget tests |
| Moving the deferral before the idle read | the read-spends-the-budget test |
| Dropping the deferral's Running condition | the test whose end was read first |
| Dropping the deferral's gate condition | the zero-budget deadline and ready-at-a-stop tests |
| Restoring the spending `consume_budget` probe | the one-unit starvation test, alone |
| Removing the ended-connection check before `send_request` | the TLS `close_notify` test and four earlier tests |
| Counting every later decision-phase poll as an ended connection | the TLS session-ticket test, alone |
| Writing `POST ` to the raw stream after a failed handshake | the failed-handshake test |

A checker test shows the marker check rejecting a well-framed hello that
carries the request target or `HTTP/1.1`, which framing alone accepts.

The terminal review of round 8 found no behaviour defect, and nothing that
claimed unsent for a request that reached `send_request`. It found five gaps:
- moving `send_request` before the gate check passed every test (verified:
  the whole package suite stayed green);
- the socket tests took a decision poll, or a 100 ms pause, as proof of
  what the client had read;
- four TLS setup checks lacked the marker check;
- the peer-end wording omitted that a ready stop outranks an end;
- this record misstated two hyper return values.

Round 9 adds a stopped-allow test that watches for the queuing wake. It
composes the socket tests from the production pieces with observed reads, so
each case is released on what the client's read returned, and replaces the
pause-based test with them. It shares the marker check across every TLS setup
check and corrects the wording.

Each of these mutations, run alone and restored (local macOS arm64), failed:

| Mutation | Failing tests |
| --- | --- |
| Queuing before the gate check | the stopped-allow test, alone |
| Removing the ended-connection check | six tests, among them both observed socket cases and the TLS `close_notify` case |
| Counting later decision-phase polls as ended | both TLS tests |
| Restoring the spending probe | the one-unit test |
| A fragment after a failed handshake | the failed-handshake test |

The terminal review of round 9 found no behaviour defect. It found three
test gaps:
- moving `send_request` between the gate check and the ended-connection
  check passed every test, because hyper has closed the receiver on that path;
- nothing pinned that no read follows the verdict;
- two setup tests took their deadline before building the HTTPS client.

It also found that the converse was stated on the read rather than on the
connection's state (an idle flush can fail too), that the cooperative wake
was overstated, and that the settlement example took any 2xx head as a
receipt.

Round 10 routes the call through `hand_off`, which test builds count. The
unsent tests now require no call and a handoff exactly one. It adds a test in
which an end arrives during the verdict's own poll, prepares those requests
first, and corrects the wording and the example.

Each of these mutations, run alone and restored (local macOS arm64), failed:

| Mutation | Failing tests |
| --- | --- |
| The handoff before the gate check | the stopped-allow, late-allow and ended-connection tests |
| The handoff between the gate check and the ended check | the ended-connection test, through the count alone |
| Polling the connection again after a ready verdict | the during-the-verdict test, alone |
| Removing the ended check | six tests |

The terminal review of round 10 again found no behaviour defect. It found:
- the two interrupted-decision tests did not count handoff calls;
- nothing distinguished a fresh cancellation read after the verdict from one
  cached at the start of the verdict's poll;
- the TLS drain could miss plaintext that a handshake read had already
  decrypted;
- the fixture's decision treated a dropped release as an allow;
- wording gaps: the `Verdict` rustdoc's converse, the `block_on` wake, a
  ticket's read result, and the budget limit for plain sends.

Round 11 counts handoffs in the interrupted tests. It adds a context-form test
whose decision cancels the owner inside its own final poll, a hand-driven
rustls client control for the drain, and an explicit release failure, and it
corrects the wording.

Each of these mutations, run alone and restored (local macOS arm64), failed:

| Mutation | Failing tests |
| --- | --- |
| A handoff in the interruption branch | both interrupted-decision tests, through the count |
| A cancellation read cached at the start of each decision-phase poll, the clock still read afresh | the final-poll cancellation test, alone |
| The drain without its buffered start | the drain control, alone (3 of 3 runs) |

## Capacity and blocking work (2026-11-11)

- [AWS NAT gateway basics](https://docs.aws.amazon.com/vpc/latest/userguide/nat-gateway-basics.html)
  documents 55,000 simultaneous connections per unique destination per NAT IPv4
  address; this is not a 64–1,024 port per-destination quota.
- [Google Cloud NAT ports and addresses](https://docs.cloud.google.com/nat/docs/ports-and-addresses)
  distinguishes minimum per-VM allocation from maximum allocation and describes
  mapping reuse/TIME_WAIT. Defaults are not universal capacity limits.
- [Tokio blocking tasks](https://docs.rs/tokio/1.54.1/tokio/task/fn.spawn_blocking.html)
  cannot be aborted once started. Resolved Tokio 1.54.1 source
  `src/net/addr.rs:219` submits hostname resolution through `spawn_blocking`.
  The exchange timeout bounds waiting, not completion of a started resolver.

These sources were checked during the investigation; the exact Tokio source was
inspected locally. The [measurement assessment](../evidence/outbound-capacity-2026-11-11.md)
separates executed local evidence from deployment-specific unknowns.
