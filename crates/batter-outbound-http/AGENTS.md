# Outbound exchange guide

## Purpose

Own one send-once provider HTTP exchange on Unix. Provider meaning, replay,
idempotency keys, Retry-After, dispatch fences and reconciliation belong to the
application. Experimental under ADR-015; connection
ownership and deadline correction belong to `batter-u387`.

## Key entrypoints

- `src/client.rs`: one-origin client, immutable shared rustls configuration,
  explicit ring, TLS 1.3/1.2, ALPN http/1.1, HTTPS platform verifier and empty
  loopback roots. No process-default crypto provider.
- `src/origin.rs`, `src/limits.rs`: validated origins and bounded limits.
- `src/request.rs`: draft validation, origin-form request/Host/framing assembly,
  non-Clone prepared request and consuming send; compile-fail ownership tests.
  `RequestDraft::trailing_slash()` preserves endpoint path endings without
  admitting empty or dot segments or changing the origin root.
- `src/transport.rs`: owned TCP/TLS establishment, clock/cancellation gate and
  guarded writes above and below TLS. TLS reads may flush encrypted records.
- `src/transport/dial.rs`: bounded family/address fallback, with at most two
  TCP candidates in the exchange future, under one setup deadline; losing
  candidates drop before TLS/HTTP.
- `src/send.rs`: pre-start window, setup timeout, immediate pre-send_request
  gate, inline hyper HTTP/1 driver, phase classification and bounded body.
  Entry checks (`open`), setup (`establish`) and the post-handoff phase
  (`conclude`) are shared by both send paths; the driver is an explicit
  `Running`/`Finished` enum.
- `src/send/decided.rs`: the decided path. `after_setup` is the one branch
  after setup; the decision is invoked only after setup succeeds and polled in
  `ask` with the idle connection, which reads the stops through the gate while
  the decision is pending; only the gate and the `Driver::Finished` check
  follow an allow verdict before handoff, and `decide_on` owns the decision
  future and its scope until right after the handoff, ending the scope
  first.
- `src/decided.rs`: exhaustive must-use `DecidedExchange`, `Verdict`, opaque
  `Undecided`/`Refused`/`AllowedUnsent` evidence, eighteen stable labels and
  redacted `Debug`; `src/decided/tests.rs` pins the label table and redaction.
- `src/send/buffer.rs`: response-body storage. A fixed boxed slice whose `Drop`
  wipes the whole allocation; growth replaces it, and
  `Bytes::from_owner` gives it to a complete body. `buffer/probe.rs` is the
  `cfg(test)` destructor observer.
- `src/exchange.rs`: exhaustive must-use Exchange, opaque unsent evidence,
  stable labels, status/body retention and redacted formatting.
- `src/operation.rs`: optional OperationContext bridge; only Batter dependency.
  `send_decided_in` gives the decision a child context bounded by the
  exchange deadline; the exchange owns that scope and cancels it right after
  the handoff, or as it returns without one or is dropped.
- `src/transport/tests.rs`: deterministic handoff/queued/partial-writer stalls.
- `src/transport/decision_tests.rs`: the decision phase over the production
  gate, guarded writer and driver: stops, same-poll precedence, late verdicts,
  a connection ending while deciding or during the verdict's own poll (in
  `decision_tests/ended.rs`), drop and polling ownership, with the test-build
  count of `send_request` calls (`HANDOFFS`): none on an unsent outcome, one on
  a handoff.
- `src/send/decided/tests.rs`: the decided composition over unguarded duplex
  I/O and a paused clock: setup stops through `await_setup` and `after_setup`,
  and cancellation waking a parked exchange or arriving after the gate's
  read. `tests/budget.rs` there: a decision that spends the cooperative
  budget, a task that leaves the exchange none, a decision ready at a stop
  with the budget spent, and a delivered end read before asking.
  `tests/answered.rs`: a decision already holding Allow handed off with one
  unit of budget left.
  `tests/teardown.rs`: the request queued before any cleanup, an allow verdict
  after a stop never queued, and the scope ended before the decision future
  on every exit.
- `src/transport/tls_write_tests.rs`: real TLS buffered-request/error-read
  regressions using the same TLS assembly and driver as production.
- `src/transport/socket_decision_tests.rs`: the decision phase composed from
  the production guard, HTTP/1 handshake and `decide_on` over real loopback
  TCP, with the client's reads observed (`Observed`, `Seen`); a FIN or an
  early answer the idle read returned leaves the allowed request unsent.
  Release a decision only on such an observation, never on a poll count or a
  pause.
- `src/transport/tls_decision_tests.rs`: the same composition over the
  production TLS assembly against a hand-driven rustls server that reads the
  ClientHello in small chunks and sends one record while the decision waits,
  in two fragments synchronised on the client's raw reads: a session ticket
  (stored by the client, then handed off) or a `close_notify` with TCP open
  (`AllowedUnsent` once the plaintext read returned the end).
- `src/send/tests.rs`: a ready setup poll that consumes its connect budget.
- `src/send/body_storage_tests.rs`: body storage wiped on every exchange outcome,
  through real hyper over controlled I/O and a paused clock.
- `tests/`: preparation, before-head, body, operation, decided,
  decided-operation, wire, redaction, ClientHello and Linux trust-store
  integration suites.

## Edit here for X

Transport changes belong in client/transport/send, the decision phase in
send/decided, preparation in request/origin, and evidence vocabulary in
exchange and decided. Keep README, crate rustdoc, guarantees,
integrations, architecture, SECURITY, operations, ADR-010/015 and references
consistent. Record actual checks in the owning Bead. Recheck exact resolved
upstream APIs before dependency changes. reqwest is dev-only for the proxy
control and feature-unification controls (gzip/HTTP2); do not use it in the
normal transport. The facade feature runner rejects reqwest and hyper-util's
legacy client in the normal leaf and shipped facade example graphs.
The facade consumer lives in `crates/batter/examples/outbound_exchange`.

## Invariants

Each exchange owns a fresh TCP connection, TLS handshake and low-level hyper
HTTP/1 connection driver. Never spawn that driver/writer, introduce a pool,
reuse/resend a request or infer unsent proof from upstream error kinds.
Before handoff, cancellation then timer win over connection progress. The final
gate immediately precedes synchronous send_request, with no await in between.
After handoff, available replies win, then cancellation, then deadline. Every
write/vectored-write/flush/shutdown is gated, including the TCP stream below
TLS. Reading an available reply after stopping must not flush a late request.
No HTTP/TLS writer task can progress while the exchange future is unpolled.
Already-entered polls and kernel transmission cannot be retracted; Unknown
remains conservative after handoff. Pre-handoff expiry/cancellation is
NotStarted, setup failure/timeout is NotDispatched. Both carry opaque evidence.

A decision is invoked only after setup succeeds and polled only inside the
exchange future, never spawned. Each poll observes the idle connection, then
the decision, then the stops: a completed decision is always reported, and a
pending one is dropped at a stop. Read the stops through `gate.stopped()`
while the decision is pending, never only through the timer: a decision that
spends the cooperative budget makes Tokio's `Sleep` report pending after its
deadline. Poll the cancellation future and then the timer before that read so
that another poll is arranged; the gate read after them decides, so a stop
arriving while they are polled still ends the poll. The setup wait reads its
stops directly before every poll too, because `tokio::select!` polls no
branch without budget. While the connection runs and the gate is open, a
poll whose idle read leaves no cooperative budget must not ask the decision:
yield through `poll_proceed`, which spends no budget, so no handoff follows
a read that stopped for lack of budget. Never take budget on the decision's
behalf: a decision that needs its last unit would starve. With the gate
stopped, ask as usual, so a ready verdict is still reported. After an allow verdict only
`gate.stopped()` and the `Driver::Finished` check precede `send_request`, with
no await, and the exchange keeps the completed decision future and its scope
until right after the handoff, so no application destructor runs in between;
every exit ends the scope before destroying the decision future.
Decided unsent proof rests only on `send_request` never being called; keep
that call inside `hand_off`, which test builds count, and assert the count in
every unsent test. Never derive it from `try_send_request`'s returned request, `is_closed`,
`poll_ready` or a hyper error. Every variant for which `proves_unsent()` holds
carries package-constructed, non-Clone evidence; never add one that holds only
application values, and do not claim the evidence is tied to its exchange.
State peer-end detection in the words of the frozen property: an end that
the exchange's own idle read returned before the verdict yields
`AllowedUnsent(ConnectionEnded)` with no request bytes at the peer; a refusal
in the same situation is `Refused`. A stop ready when an allow verdict arrives
outranks the end. A missed end must lead to `Handed`, never to an unsent
outcome, and no unsent return may follow `send_request`. Keep Tokio's read mechanics (readiness, budget, task-dump
tracing) in `docs/references/outbound-http.md` only, and point there. Keep the
idle read cooperative: tokio-rustls relies on the budget to bound its read loop. The
decision has no budget of its own. The gate owns only the decision's
placement; what it checks stays application policy.

Preserve one head/body deadline, bounded body buffering, status retention,
sensitive header values and value-free formatting, including a decision's
values. Keep request ownership, exhaustive outcomes, twelve stable `Exchange`
labels and eighteen `DecidedExchange` labels, one variant per stop point.
No provider policy or telemetry.
`ZeroizingBuffer` is the only owner of response-body allocations: never
accumulate a body in a growable container or release one past its destructor.
Keep the wipe claim to that storage, not hyper, rustls, kernel buffers or caller
copies.
Do not generalize this ready-result precedence to arbitrary application futures.
No core dependency outside `operation`; never depend on the facade/adapters.
New Linux/macOS claims require executed evidence; historical macOS checks in
`batter-8e8r` predate the owned transport. Local macOS arm64 runs of the
package suites for the decision gate are recorded in `batter-0naj.1`; they are
not hosted evidence.

## Common commands

- `cargo test -p batter-outbound-http --all-features --locked`
- `cargo test -p batter-outbound-http --no-default-features --locked`
- `cargo clippy -p batter-outbound-http --all-targets --all-features --locked -- -D warnings`
- `cargo doc -p batter-outbound-http --all-features --no-deps --locked`
- `bash scripts/verify.sh`
