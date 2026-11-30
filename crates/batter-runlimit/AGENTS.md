# Runlimit adapter

## Purpose

Own quota-to-work execution and optional authenticated HTTP assembly, and make
the native Runlimit packages reachable through one facade dependency. Native
Runlimit retains policy validation, hashing, atomic storage and transaction
disposition. This is a Unix-only adapter, not a limiter or authentication service.

## Key entrypoints

- `src/lib.rs`: public quota exports, optional HTTP module selection, and the
  `native`/`memory`/`postgres`/`native_transport` reexports of the native packages.
- `src/quota.rs`: nonempty native checks, typed consumption bridge and factory execution.
- `src/quota/observation.rs`: private consuming unstarted/started observation owners;
  the runner publishes native terminal facts before invoking work.
- `src/http.rs`: owned async authentication, native-peer subject selection and opaque serving.
- `src/http/test_client.rs`: the `TestClient` synthetic transport over
  `batter_axum::low_level::RouterClient`.
- `src/attempts.rs`: native pre-authentication reserve, verification, receipt claim,
  transactional final decision and native completion; no limiter persistence here.
- `src/maintenance.rs`: `register_in`, the canonical supervised PostgreSQL limiter
  construction, which registers expired-row cleanup as a periodic component and
  returns the `MaintainedLimiter` to serve with.
- `src/grants.rs`, `src/grants/inventory.rs`: per-operation native grant fragments.
- `batter-axum/src/quota_observation.rs`: the retained HTTP fact writer and read-only observation.
- `tests/quota.rs`, `tests/http.rs`: native memory, interrupted execution and actual serving.
- `../batter/examples/quota_service.rs`: runnable facade consumer without the reference service.

## Edit here for X

Native backend algorithms belong in `runlimit/`. This package only classifies
native failures and composes operational ownership. Keep optional memory,
PostgreSQL, HTTP and the two native transport features independent; tests must
not hide graph leakage via workspace feature unification. A new feature needs a
`scripts/check_runlimit_features.py` graph expectation and a reachability import;
that runner enumerates every subset and fails on a declared feature it does not
map. Future facade imports must follow actual layout.

## Invariants

The reexported namespaces are the native packages themselves, never wrappers, so
facade and direct paths keep one type identity. Keep `native_transport` named
apart from `http`: `http` is this adapter's protected quota-before-body assembly,
while `native_transport::axum` leaves subject derivation, rejection mapping and
response selection to the caller and acquires no operation deadline, admission
ordering or telemetry, and `native_transport::http` serializes an unstable
Internet-Draft header set. `native-http` and `native-axum` must never select
`axum`, `batter-axum` or the `http` module, and the module documentation's caller
obligations stay current when a native transport API changes.

One native atomic batch precedes work. Never split it into sequential checks or
automatically retry/refund. Same parent deadline bounds admission and work.
`Quota::run` erases the native check and the admitted `Send` work future once
each, and `AttemptRunner::run` erases native admission, so consumer work and
native acquisition never enter the caller's future; `tests/future_size.rs`
bounds them. The internal HTTP seam keeps its direct work path.
An admitted quota does not establish factory invocation or application success.
Take the observation writer before calling application authentication/handlers;
forwarded headers and prior principal extensions are not subject authority.
`HttpQuota` owns subject-key derivation: the selector receives a
`SubjectDeriver` for the policy it checks and returns only the
`DerivedSubject` that deriver makes, so never accept a `SubjectKey` from
application code on this path.
Protected routes are the default; public probes require `with_public_probes`
and a `PublicProbes` builder of literal GET paths. Reject capture and
catch-all patterns at registration before Axum can match protected paths. Guard the complete protected
Router, including its custom fallbacks. Never accept an arbitrary Router for
public probes: Axum retains custom method fallbacks after `reset_fallback`.
Only declared GET/HEAD probe handlers may bypass admission, authentication and
quota; unsupported methods use Axum's default 405 without a custom handler.
Preserve a protected root fallback when provided, and the default unmatched
404 otherwise.
Handlers extract `Authenticated<P>`, never raw `Extension<P>` for authority,
and `batter_axum::AdmittedRequest` for the admitted context and correlation.
`TestClient` holds a `batter_axum::low_level::RouterClient` and only inserts
the synthetic peer before delegating, so it inherits the adapter's
arrival-shaped entry check, `InProcessRefusal` refusal and marker removal.
Never dispatch the prepared Router directly or copy that check here; the
refusal must precede admission, authentication and the native quota check.
The adapter's check detects Axum routing records and its own private request
records, so a map with Batter's records and no Axum record is refused there
too; a test in `tests/http/reused_routing.rs` first asserts that no Axum
record is left, then covers it with no authentication and no quota consumed,
and another replays a bare `Router`'s map, which only the routing check
refuses.
The allowed result retains native scalar decision metadata without exposing a
denial arm. Match every native `DenialView` reason explicitly; a future reason
must force an adapter and contract update when the native contract changes.
Authentication meaning and explicitly unguarded probe routes remain application
policy. PostgreSQL pools, migrations and setup are not implemented or implicitly
performed. Expiry maintenance is: `maintenance::register_in` is the only
constructor of `MaintainedLimiter`, so the canonical path cannot produce a
PostgreSQL limiter without registered cleanup. It runs the native
`cleanup_expired` on the limiter's own pool and login, never a second cleanup
query, and derives each run's budget from the native acquisition and operation
timeouts so native classification precedes that budget's expiry during ordinary
running; earlier startup or shutdown boundaries can interrupt it. Every
maintenance failure stays recoverable. A native `postgres` limiter used directly
remains the named, unmaintained low-level form. Keep the grant inventory's
cleanup requirements equal to what the native cleanup statements read.
No body-stream, detached-task or remote rollback guarantee is added.

Attempt verification runs before acquiring the application transaction; the final
accepted/rejected decision runs inside it after a native live-receipt claim.
Business rejection is a committed typed value so failure audit and retry state
survive together. Infrastructure errors roll back. Require `PgProfiledPool` with
one authoritative schema, binding native admission and completion to its explicit
policy. Use `batter_sqlx::run_atomic_profiled_in`
for operation-budget outcome retention; never rebuild a post-commit cleanup/reset
protocol here. Lease expiry after a locked claim does not revoke that transaction.
A completion that never submitted `COMMIT` keeps the conservative
`CommitUncertain` observation, because `decide` runs arbitrary application SQL.

## Common commands

```sh
cargo test -p batter-runlimit --all-features --locked
BATTER_SQLX_ADMIN_URL=postgres://... cargo test -p batter --features runledger,runlimit-postgres --test grants_live --locked -- --ignored --test-threads=1
cargo run -p batter --features runlimit-memory,runlimit-axum --example quota_service --locked
python3 scripts/check_runlimit_features.py
```
