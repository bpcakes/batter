# Testing and failure-contract coverage

[Documentation index](README.md) · [Contracts](guarantees.md) ·
[Coverage map](#authored-coverage-map) · [Live suites](#explicit-reference-compatibility-probes)

## Verification

From the repository root, with the pinned Rust 1.100.0 toolchain:

```sh
bash scripts/verify.sh
```

Rust 1.100.0 is also the declared minimum; there is no separate MSRV run.
Prerequisites include Python 3.9+, Docker for native Runledger PostgreSQL 18
tests, loopback TCP, Unix subprocess permissions and a host certificate store.
Initial dependency and file-budget-runtime downloads require network access.

The script owns the complete local sequence: formatting, file budgets, four
Clippy configurations, six test-matrix parts, rustdoc with warnings denied and
all five HTTP smoke profiles. It fails on any unsuccessful command and preserves
the Cargo-generated lockfile. Do not repeat a successful matrix unless later
changes or environment differences invalidate its result. Record outcomes and
limitations in the owning Bead. Backend changes require the complete run.

Run it from a foreground shell. A background job in a non-interactive POSIX shell
can inherit ignored SIGINT/SIGQUIT dispositions, breaking the signal tests; reset
them to defaults before exec if a background launch is necessary.

The standalone [at-rest portability gate](../scripts/check-batter-at-rest-portability.sh)
runs separately in CI. Hosted Rust job selection belongs to
[ci_plan.py](../scripts/ci_plan.py); a planner failure selects the full run.
Weekly CI checks floating stable. A workflow definition is not evidence that it ran.

<a id="verification-commands"></a>

### Focused commands

```sh
python3 scripts/test_matrix.py workspace
python3 scripts/test_matrix.py no-default-features
python3 scripts/test_matrix.py doctests
python3 scripts/test_matrix.py consumers
python3 scripts/test_matrix.py runlimit
python3 scripts/test_matrix.py scripts
cargo fmt --all -- --check
bash scripts/check_file_budget.sh
python3 -m unittest discover -s scripts -p 'test_*.py' -v
```

Use a focused part while developing; it does not replace a required complete run.

| Matrix part | Scope |
| --- | --- |
| `workspace` | All-feature workspace tests, reference-runner controls, hostile configuration and optimized adapter future-size tests. |
| `no-default-features` | Minimal core/facade, standalone outbound leaf, and the shipped outbound example without dev-only reqwest features. |
| `doctests` | Workspace all-feature rustdoc examples, including compilation failures for invalid compositions. |
| `consumers` | Facade feature checks, native/source-copy consumers and graph/tool controls. |
| `runlimit` | Native default-feature tests, which include the profile-independent corrupt-state test, and workspace graph checks. |
| `scripts` | Bounded process, smoke, live-runner and consumer controls. |

[test_matrix.py](../scripts/test_matrix.py) owns the exact inventory and ordered
batches. Do not run conflicting reference executable feature builds together:
Cargo can replace the shared binary while a peer test is still launching it.
The matrix rejects those schedules. Its bounded subprocess runner retains every
outcome, stops later batches after failure, and treats overflow, interruption or
incomplete output as failure. These bounds do not prove detached descendants stopped.

Jig is used only for its pinned standalone file-budget checker. Local checks
compare against `origin/master`; use
`scripts/jig file-budget check --strict-inventory` for all governed files.
Keep the 800-line Rust ceiling and exact imported-file ceilings intact. No Jig
plans, receipts, gates or MCP registration are required.

## Authored coverage map

This is a navigation map, not an assertion that every suite passed on this tree.
Tests and the matrix own the executable inventory; contracts live in
[guarantees](guarantees.md) and package rustdoc.

| Contract | Owning tests |
| --- | --- |
| Deadline clamping, refusal, cancellation, tracked invocation and retry | [Core tests](../crates/batter-core/tests/), especially `operation`, `tracked_operation` and `retry`. |
| Owned phases, finalization and acquisition publication | [Phased operation](../crates/batter-core/tests/phased_operation.rs), [native acquisition](../crates/batter-core/tests/native_acquisition.rs), [cleanup acquisition](../crates/batter-core/tests/cleanup_acquisition.rs). |
| Critical/finite task ownership, shutdown, readiness and retained errors | [Core tests](../crates/batter-core/tests/), especially `lifecycle`, `process_ownership`, `shutdown_causes`, `protected_startup` and `driver_observer`. |
| Commands, signals, cleanup and dispatch destruction | [Command](../crates/batter-core/tests/command.rs), [command signals](../crates/batter-core/tests/command_signals.rs), core `cleanup` and `scoped_dispatch` targets. |
| Serial maintenance, health and freshness | [Periodic](../crates/batter-core/tests/periodic.rs), core health/readiness targets. |
| Panic-hook ownership and redacted reports | [Hook ownership](../crates/batter/tests/panic_hook_ownership.rs), core `panic_hook` and `report_redaction` targets. |
| Settings and diagnostic exclusion | Core settings tests, [environment ownership](../crates/batter/tests/process_environment_ownership.rs), reference `configuration`, SQLx example diagnostics. |
| Browser transport and HTTP composition | [Browser](../crates/batter-axum/tests/browser.rs), [route groups](../crates/batter-axum/tests/route_groups.rs), [operational](../crates/batter-axum/tests/operational.rs), and adapter rustdoc. |
| HTTP/1.1 traffic, streaming and disconnect limits | [HTTP transport tests](../crates/batter-axum/tests/), [ADR-008](adr/008-http-transport-ownership.md) and [ADR-009](adr/009-http-lifetime-observations.md). |
| Send bounds, future size and composed consumers | Core `send_futures`, [SQLx future sizes](../crates/batter-sqlx/tests/future_size.rs), Runlimit future sizes and facade consumer targets. |
| Profiled SQLx scopes, query/transaction completion and uncertainty | [SQLx tests](../crates/batter-sqlx/tests/), including ignored `atomic_live`, profile and verification targets. |
| Managed routines/triggers, release fences and scoped application SQL | [Managed live tests](../crates/batter-sqlx/tests/managed_objects_live.rs). |
| Native invocation phases, settlement and handler testing | [Runledger adapter tests](../crates/batter-runledger/tests/), native [runtime tests](../runledger/runledger-runtime/tests/). |
| Quota, authenticated attempts and maintenance | [Runlimit adapter tests](../crates/batter-runlimit/tests/) and native package tests. |
| Outbound wire behavior and phase-owned evidence | [Outbound tests](../crates/batter-outbound-http/tests/) and facade `outbound_exchange` example tests. |
| Outbound decision gate placement and evidence | Private [decision tests](../crates/batter-outbound-http/src/transport/decision_tests.rs) over the production gate, guarded writer and driver, which count the decided path's `send_request` calls in test builds (none on an unsent outcome, one on a handoff), end the connection on a failed idle flush, and hand off an end that arrives during the verdict's own poll; private [composition tests](../crates/batter-outbound-http/src/send/decided/tests.rs) of setup stops, a budget-spending decision, a task without budget during setup and while deciding, a deadline passing while the stop sources are polled, the cancellation and deadline wakeups and the cancellation race, a peer end read before asking with the budget spent, also when the read itself spends it or the end was already read, with their [budget tests](../crates/batter-outbound-http/src/send/decided/tests/budget.rs), an [answered-decision test](../crates/batter-outbound-http/src/send/decided/tests/answered.rs) that hands off with one budget unit left, and [teardown tests](../crates/batter-outbound-http/src/send/decided/tests/teardown.rs) of queue-before-cleanup and scope-first order, over a paused clock; private [socket decision tests](../crates/batter-outbound-http/src/transport/socket_decision_tests.rs) and [TLS decision tests](../crates/batter-outbound-http/src/transport/tls_decision_tests.rs) that compose the production guard, TLS assembly, HTTP/1 handshake and decision phase over real loopback sockets and release the decision only on an observation of what the client's own read returned: a FIN or early answer over TCP, and over TLS a session ticket the client stored or a `close_notify` the plaintext read returned, each sent in two fragments by a hand-driven server that splits the ClientHello, whose drain a hand-driven rustls client control checks; a starved setup through the public `send_decided` that ends at the client's connect timeout; [order tests](../crates/batter-outbound-http/src/send/decided/tests/order.rs) that record one poll's order and inject a cancellation during the timer's poll; cancellation inside the setup poll that returns the connection; and the package's `decided`, `decided_operation` and `decided_scope` suites, including a response over the caller's limit in both forms and a descendant waker that checks the decision context as its scope ends, bounded on its own thread. |
| Outbound capacity observations (opt-in) | Run `python3 scripts/measure_outbound_http.py`; [executed scope and limits](evidence/outbound-capacity-2026-11-11.md). The scripts matrix compiles the probe with `--check`; timing is not a CI threshold. |
| Outbound response-body wiping before deallocation | Private [buffer](../crates/batter-outbound-http/src/send/buffer/tests.rs) and [body-storage](../crates/batter-outbound-http/src/send/body_storage_tests.rs) tests, with a `cfg(test)` destructor probe. |
| External single-dependency adoption | [Consumer sources](../consumers/README.md) and [source-copy checker](../scripts/check_single_facade_consumer.py). |
| Verification selection and process failure behavior | [Script controls](../scripts/), especially `test_verify`, `test_parallel_process`, `test_ci_plan` and live-runner controls. |

## Owned phase and acquisition handoff regression

The phased-operation and native-acquisition suites cover failed work,
cancellation, destruction panics, unpolled owners, retained publication, LIFO
cleanup and private success proofs. They verify locally owned resources and
outcomes; they do not establish remote effect settlement. See the
[assessment](adr/010-agent-only-consumption.md#owned-phase-and-acquisition-handoff-assessment-batter-jxj2).

## Testing a job handler without a worker

```sh
cargo test -p batter-runledger --features test-support --locked
```

`test_support::HandlerInvocation` drives native handler dispatch without a queue,
worker or database. `src/test_support/invocation_tests.rs` and `handler_progress` cover first-poll
budgets, retained progress, returned failures, panic handling and invocation exit.
This facility applies no durable persistence or retry policy.

## Managed routines and triggers

The SQLx managed live suite covers migration-before-apply, routine/trigger
replacement, constraint-trigger identity, privileges, lock ordering, release
fences, verifier integrity and interruption. The exact cases are selected by
[sqlx_live.py](../scripts/sqlx_live.py); ordinary tests leave external cases ignored.
See [ADR-013](adr/013-managed-database-objects.md).

## Explicit reference compatibility probes

Provision disposable external fixtures and satisfy the prerequisites documented
in the [SQLx guide](../crates/batter-sqlx/README.md) and
[reference compatibility manifest](reference-compatibility.md), then run:

```sh
bash scripts/test_sqlx_live.sh
bash scripts/test_reference_live.sh
```

The runners fail closed on missing prerequisites or inventory mismatches. SQLx
requires `DATABASE_URL`, `BATTER_SQLX_AUTH_ACCEPT_URL` and
`BATTER_SQLX_ADMIN_URL`; the reference runner checks independent cluster identity
and its selected schema/authority policy. Never point these commands at a
non-disposable database. Provisioning remains external to Batter.

Native Runledger's PostgreSQL 18 Docker tests are different: they run in ordinary
workspace verification through its own test-support package. Do not infer an
external Batter live-suite result from those native tests or from a runner-control test.

For the reference suite, set `POSTGRES_TEST_ADMIN_URL` and
`POSTGRES_TEST_OBSERVER_URL` to two dedicated disposable local PostgreSQL 18
clusters. The primary requires superuser authority, SCRAM host authentication,
`autovacuum` and `track_counts` enabled, `autovacuum_naptime <= 5s`, and
`max_prepared_transactions > 0`. Provision it with, for example,
`postgres -c autovacuum_naptime=1s -c max_prepared_transactions=10`.
The secondary must have a different cluster identity and allow
`pg_catalog.pg_control_system()`; if access was revoked, grant EXECUTE to its
observer login in the selected administrative database. No target fixture
databases are created on the secondary. Keep unrelated workloads and connection
producers off both endpoints; failure controls briefly lock system catalogs.

Use explicit URL credentials. The native preflight rejects ambient `PG*`
entries, missing/remote/TLS-required endpoints, unsupported query parameters,
equal cluster identities and insufficient authority before fixtures run.
Both endpoints are validated before either connection opens. The startup probe
checks actual SCRAM authentication for its disposable database; preflight alone
cannot certify database-specific `pg_hba` rules. Passfiles are not consulted.

The reference runner builds both executables with `metrics-export`, verifies the
exact inventory declared in [reference_live.py](../scripts/reference_live.py),
executes it serially, and requires the separate maintenance-session and provider
state probes. Zero tests, skipped cases, inventory mismatches and watchdog kills
are failures. Inventory size belongs to the runner rather than this guide.

## Managed application SQL regression

The maintained `managed_objects_live/application_sql` and
`application_failures` cases exercise restricted callers, atomic publication,
callback rejection, integrity changes and uncertain transaction outcomes. They
are included in the explicit SQLx live inventory.

## Seeded scheduling exploration

The core scheduling suite exercises seeded multi-worker lifecycles, finite
admission, accounting, cancellation and escalation with bounded subprocess
observation. Seeds reproduce scenario choices, not Tokio scheduling. Mutation
and delayed-start controls reject vacuous accounting and watchdog success.
Use [scheduling tools](../scripts/stress_scheduling.py) for the maintained runner;
a finite corpus is not exhaustive concurrency evidence.

## Non-yielding subprocess tests

Blocking polls run in subprocesses owned by an external watchdog. The private
[process machinery](../test-support/README.md) retains output and termination
evidence while bounding the parent test. Linux-only orphan/reaping cases do not
establish macOS behavior. Process kill is not evidence of application finalization
or general task preemption.

## Browser credential transport

The adapter browser and route-group suites cover origin validation, cookie
transport, mutation signals, browser-policy rejection and private-response
headers. They test transport policy, not credential meaning, authorization or CORS.

## HTTP route groups

`route_groups` and rustdoc cover inventory agreement, route matching,
group-specific policies, browser credentials, admitted extraction and invalid
composition rejection. Test expectations distinguish public probes, protected
routes and unmatched fallback behavior.

## Axum operational defaults

The operational suite covers readiness decisions, trusted renderer metadata,
admission precedence, generated correlation and transport peer identity.
Real-socket cases compare the peer with the client's own socket address;
forwarded headers cannot supply that authority.

## Sealed HTTP assembly and the in-process client

Compile-fail examples reject access to an assembled raw router and unregistered
serving. In-process tests select an explicit synthetic peer through the opaque
client. They exercise boundary assembly without claiming socket provenance.
Route-group tests refuse a whole extension map reused from an earlier dispatch,
and [Runlimit's reused-routing tests](../crates/batter-runlimit/tests/http/reused_routing.rs)
prove its test transport shares that refusal before lifecycle admission,
authentication, the quota check, a public probe or a handler runs, accepts a
fresh request's application extensions and strips a forwarded refusal marker.
Two tests in the same file exercise each check without the other. One covers a
map that keeps only the adapter's own request records: once the only Axum
record of an `OPTIONS *` dispatch, its `OriginalUri`, is removed, and the test
has asserted that no Axum record is left, the request is still refused, with no
authentication, no quota consumed and no completion event. The other replays a
map from a bare Axum `Router`, which holds routing records and no Batter
record. The `batter-axum` routing-record maps and one of the reference
service's maps also come from a bare `Router`, so a private record cannot mask
the routing check, and the in-crate tests require one fixture per entry of the
shared private-record list, holding only that record.

## Probe response policy

Operational probe cases verify library-selected statuses, application-rendered
bodies, dependency freshness and response policy outside ordinary admission.
Readiness tests distinguish starting, running, draining and stopped states.

## Serving over a generic listener

The adapter's operational and TLS-serving targets cover native registration,
startup acknowledgement, listener abandonment, pending handshakes and graceful
streaming drain. Application-owned TLS configuration and listener-spawned
descendants remain outside the registration guarantee.

## HTTP/1.1 instrumented lifetime observations

The adapter transport suite separately observes handler/response, body,
connection and server-wrapper lifetimes. Streaming-body survival after wrapper
abort is an explicit limit, not successful cleanup. See
[ADR-009](adr/009-http-lifetime-observations.md) for measured scope.

## Fixture infrastructure regression and mutation checks

SQLx fixture tests and live-runner controls cover acquisition/finish ownership,
retained failures, endpoint prerequisites, cache identity and interruption.
Fixture provisioning belongs to the external harness; fixture tests do not prove
the termination of arbitrary server sessions or detached work.

The process-ownership `bounded_refresh` tests exercise the migration's exhaustive
bulkhead outcome mapping: fatal work drains with its original cause after receipt
disposal, while refusal and interruption remain explicit nonfatal receipt values.

The async bulkhead `dispatch` regression holds capacity, polls a waiter under
one subscriber and drops it under another. It checks that both uncalled callback
captures are destroyed exactly once, their nested spans close under the first
subscriber, and neither the factory nor resolver runs.

## Provider lease and retry boundary probes

Reference provider tests exercise application-owned idempotency, payload
matching, lease fencing, lookup-before-replay and terminal outcomes against a
loopback fixture. These protocols do not establish arbitrary provider behavior
or exactly-once execution. Database-backed cases remain explicit live probes.

The reference worker's `panic_policy` unit regression exercises its production
failure classifier for construction, polling and destruction panics in either
phase, including a retryable finalization error. The ignored
`provider_state_lock_and_retry_boundaries` test also drives production work
against a blocked dispatch-fence transaction, covering outer and nested deadline
ordering. It verifies finalization of both an uncommitted fence and a committed
fence whose work result was withheld. The latter models retained commit
uncertainty; it does not emulate a lost wire-level COMMIT acknowledgement.
The same live test expires work after admission but before callback entry,
using a scoped tracing subscriber at the nested operation's preflight boundary.
Awaiting and retryable-undispatched rows remain eligible for retry without a
dispatch fence; reconciliation retains its existing fence. All three cases
exercise the production handler and assert the native timeout classification.
The admission and pending-fence wrappers delegate `settle_late` to that handler.
They assert that retained admission and nested fence-interruption actions select
late settlement without falling back to ordinary finalization, while outer
interruption with no returned value uses ordinary finalization.

The invariant-recovery probe corrupts a retained payload in its disposable
database and observes the real recovery UPDATE waiting on an effect-row lock.
It holds the lock beyond the entire work budget, then releases it while the
original native deadline remains live. The last-attempt handler must return the
manual-resolution failure and retain `retained_state_invariant` in the database.
This checks phase placement, not wire-level commit acknowledgement loss.

## Outbound exchange facade example

```sh
cargo test -p batter --no-default-features --features outbound-http --example outbound_exchange --locked
```

The example is also part of ordinary verification. It runs the owned transport
without the outbound package's dev-only reqwest features. Package wire tests
separately control handoff, TLS writes, deadline/cancellation and response bounds.

## Outbound decision gate guard mutations

The round-17 sweep of `batter-0naj.1` (2026-12-01, local macOS arm64, Rust
1.100.0) enumerated the mutation points of the decision path's production code
by four kinds:
- every condition removed, negated, or weakened by dropping one term of a
  conjunction;
- every early return removed;
- every adjacent pair of statements whose order a criterion fixes swapped;
- wiring, an argument replaced.

Each mutation was applied alone,
`cargo test -p batter-outbound-http --all-features --locked` ran, and the
source was restored.

**Coverage is partial.** The owner stopped the loop before the sweep
finished. It ran every mutation point of those kinds in `setup_or_stop` and
`ask` in `src/send/decided.rs` at this commit: 28 points, 26 of them killed
and 2 equivalent, as explained below.

The other 52 enumerated points were not run in this sweep:
- `run`, `after_setup`, `decide_on` and `stopped` in the same file;
- the altered parts of `src/send.rs`: `open`, the post-result checks of
  `await_setup`, `into_not_asked`, `Driver::poll`, `drive` and `conclude`;
- the shared `Gate::stopped`;
- `send_decided_in` and `DecisionScope` in `src/operation.rs`;
- `send_decided` in `src/request.rs`;
- `proves_unsent` in `src/decided.rs`.

Earlier rounds ran many of those guards on their own trees; that table
follows.

Test names are relative to the package:
- `decision_tests`, `ended`, `socket_decision_tests` and `tls_decision_tests`
  are under `transport`;
- `budget`, `teardown`, `answered`, `order` and the setup tests are under
  `send::decided::tests`;
- the rest are integration tests, named with their file.

| # | Where | Kind | Mutation | Result |
| --- | --- | --- | --- | --- |
| 1 | `setup_or_stop` | early return removed | the gate read before each setup poll | killed by `budget::a_stalled_setup_polled_without_budget_still_stops` |
| 2 | `setup_or_stop` | condition negated | stop when no stop is ready | killed by `a_starved_setup_through_the_public_entry_ends_at_the_connect_timeout`, `budget::a_stalled_setup_polled_without_budget_still_stops` and 2 more |
| 3 | `setup_or_stop` | early return removed | the connect-deadline read before each setup poll | killed by `a_starved_setup_through_the_public_entry_ends_at_the_connect_timeout`, `budget::a_stalled_setup_polled_without_budget_still_stops` |
| 4 | `setup_or_stop` | condition negated | time out while the connect deadline is ahead | killed by `a_starved_setup_through_the_public_entry_ends_at_the_connect_timeout`, `budget::a_stalled_setup_polled_without_budget_still_stops` and 3 more |
| 5 | `setup_or_stop` | order swapped | the connect deadline read before the gate | killed by `budget::a_stalled_setup_polled_without_budget_still_stops` |
| 6 | `ask` | statement removed | the idle connection's poll | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` and 8 more |
| 7 | `ask` | order swapped | the deferral before the idle read | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read` |
| 8 | `ask` | order swapped | the decision polled before the deferral | killed by `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll`, `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read` and 1 more |
| 9 | `ask` | order swapped | the cancellation future polled before the decision | killed by `order::one_poll_drives_the_connection_then_the_decision_then_cancellation_then_the_timer` |
| 10 | `ask` | order swapped | the timer polled before the cancellation future | killed by `order::a_cancellation_arriving_during_the_timer_poll_ends_that_poll`, `order::one_poll_drives_the_connection_then_the_decision_then_cancellation_then_the_timer` |
| 11 | `ask` | order swapped | the gate read between the cancellation and timer polls | killed by `order::a_cancellation_arriving_during_the_timer_poll_ends_that_poll` |
| 12 | `ask` | order swapped | the gate read before both stop polls | killed by `a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll`, `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll` and 1 more |
| 13 | `ask` | early return removed | the budget deferral | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` |
| 14 | `ask` | conjunction weakened | the deferral's Running term dropped | killed by `budget::after_the_end_is_read_a_poll_without_budget_still_takes_the_verdict` |
| 15 | `ask` | conjunction weakened | the deferral's no-budget term dropped | equivalent: `poll_proceed` returns `Pending` exactly when the task has no budget left; with budget it returns `Ready`, and its guard, dropped unspent, restores the unit, so the dropped term is implied by the remaining one |
| 16 | `ask` | conjunction weakened | the deferral's open-gate term dropped | killed by `budget::an_exchange_polled_without_budget_still_stops_at_the_deadline`, `budget::with_the_budget_spent_a_decision_ready_at_a_stop_is_still_reported` |
| 17 | `ask` | conjunction weakened | the deferral's poll_proceed term dropped | equivalent: the deferral runs only with the budget spent, after the idle read in the same poll, and that read's own `poll_proceed` (Tokio 1.54.1 `registration.rs:162`; `mem.rs:402-403`) already registers the deferred wake, so the exchange is still woken; `answered::a_poll_without_budget_defers_and_arranges_the_next_poll` shows it is |
| 18 | `ask` | condition negated | the deferral when the connection has finished | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` and 1 more |
| 19 | `ask` | condition negated | the deferral when budget remains | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` |
| 20 | `ask` | condition negated | the deferral when the gate has stopped | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` and 2 more |
| 21 | `ask` | condition negated | the deferral when poll_proceed is ready | killed by `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` |
| 22 | `ask` | early return removed | a ready verdict ignored | killed by `answered::a_decision_already_answered_is_handed_off_with_one_unit_of_budget`, `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read` and 19 more |
| 23 | `ask` | statement removed | the cancellation future's poll | killed by `a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll`, `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll` and 3 more |
| 24 | `ask` | statement removed | the timer's poll | killed by `order::a_cancellation_arriving_during_the_timer_poll_ends_that_poll`, `the_deadline_wakes_an_exchange_parked_on_a_silent_decision` |
| 25 | `ask` | early return removed | a pending decision never interrupted | killed by `a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll`, `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll` and 7 more; 2 unfinished at the bound |
| 26 | `ask` | condition negated | a pending decision interrupted when no stop is ready | killed by `a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll`, `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll` and 22 more |
| 27 | `ask` | condition replaced | the stop futures' own results decide instead of the gate | killed by `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll`, `budget::a_decision_that_spends_the_budget_is_still_stopped_at_the_deadline` and 2 more |
| 28 | `ask` | statement added | the connection polled again after a ready verdict | killed by `decision_tests::ended::an_end_arriving_during_the_verdicts_poll_is_not_read_before_the_handoff` |

### Earlier guard runs, rounds 13 to 16

These runs used the tree of the round named, and were not repeated in round 17.
Every mutation failed the tests listed.

| Guard, and how it was removed | Failing tests |
| --- | --- |
| The idle connection is polled before the decision: polled only after a pending decision | `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read`, `teardown::the_request_is_queued_before_the_scope_ends_and_then_the_decision_is_destroyed`, `ended::a_connection_that_ended_while_deciding_is_unsent_not_unknown` |
| The idle connection is driven while deciding: not driven | the three `budget` tests that read an end, `teardown::the_request_is_queued_before_the_scope_ends_and_then_the_decision_is_destroyed`, `ended::a_connection_that_ended_while_deciding_is_unsent_not_unknown`, the socket test and both TLS decision tests |
| The budget deferral: removed | `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`, `budget::a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` |
| The deferral follows the idle read: moved before it | `budget::a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read` |
| The deferral's running-connection condition: dropped | `budget::after_the_end_is_read_a_poll_without_budget_still_takes_the_verdict` |
| The deferral's open-gate condition: dropped | `budget::an_exchange_polled_without_budget_still_stops_at_the_deadline`, `budget::with_the_budget_spent_a_decision_ready_at_a_stop_is_still_reported` |
| A completed decision outranks a ready stop: stops read first | `budget::with_the_budget_spent_a_decision_ready_at_a_stop_is_still_reported`, `teardown::an_allow_verdict_after_a_stop_never_queues_the_request`, `teardown::every_exit_without_a_handoff_ends_the_scope_before_destroying_the_decision`, `decision_tests::a_completed_decision_is_reported_even_when_a_stop_is_ready_in_the_same_poll`, `ended::a_stop_is_reported_before_an_ended_connection_after_an_allow_verdict` |
| The cancellation future is polled while the decision is pending: not polled (re-run in round 16) | `a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll`, `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll`, `cancellation_wakes_an_exchange_parked_on_a_silent_decision` |
| The timer is polled while the decision is pending: not polled (re-run in round 16) | `the_deadline_wakes_an_exchange_parked_on_a_silent_decision`; `teardown::every_exit_without_a_handoff_ends_the_scope_before_destroying_the_decision` and `decision_tests::a_decision_pending_at_the_deadline_is_dropped_and_undecided` never finished and were stopped |
| The gate read after the stop sources decides: the stop futures' own results decide (re-run in round 16) | `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll`, `budget::a_decision_that_spends_the_budget_is_still_stopped_at_the_deadline`, `budget::an_exchange_polled_without_budget_still_stops_at_the_deadline`, `decision_tests::cancellation_wins_over_the_deadline_while_the_decision_is_pending` |
| The gate read follows both stop-source polls, on the round-16 order (timer first, reverted in round 17): read between them, or before both (round 16) | `a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll`, `budget::a_deadline_passing_while_the_stops_are_polled_ends_that_poll`, for either placement |
| The gate reads cancellation before the clock: clock first | `decision_tests::cancellation_wins_over_the_deadline_while_the_decision_is_pending` |
| The gate check after an allow verdict: removed | `budget::with_the_budget_spent_a_decision_ready_at_a_stop_is_still_reported`, `teardown::an_allow_verdict_after_a_stop_never_queues_the_request`, `teardown::every_exit_without_a_handoff_ends_the_scope_before_destroying_the_decision`, `decision_tests::a_completed_decision_is_reported_even_when_a_stop_is_ready_in_the_same_poll`, `decision_tests::an_allow_verdict_after_the_deadline_never_hands_off`, `ended::a_stop_is_reported_before_an_ended_connection_after_an_allow_verdict` |
| The connection-ended check after an allow verdict: removed | the three `budget` tests that read an end, `ended::a_connection_that_ended_while_deciding_is_unsent_not_unknown`, `ended::a_connection_whose_idle_flush_fails_while_deciding_is_unsent` (round 14), the socket test and the TLS `close_notify` test |
| The gate check precedes the ended check: swapped | `ended::a_stop_is_reported_before_an_ended_connection_after_an_allow_verdict` |
| The handoff follows both checks: made before the gate check | `teardown::an_allow_verdict_after_a_stop_never_queues_the_request`, `decision_tests::a_completed_decision_is_reported_even_when_a_stop_is_ready_in_the_same_poll`, `decision_tests::an_allow_verdict_after_the_deadline_never_hands_off`, `ended::a_connection_that_ended_while_deciding_is_unsent_not_unknown`, `ended::a_stop_is_reported_before_an_ended_connection_after_an_allow_verdict`, the socket test and the TLS `close_notify` test |
| The handoff follows the ended check: made between the checks | `ended::a_connection_that_ended_while_deciding_is_unsent_not_unknown`, the socket test and the TLS `close_notify` test |
| No read between the verdict and the handoff: the connection polled again after a ready verdict | `ended::an_end_arriving_during_the_verdicts_poll_is_not_read_before_the_handoff` |
| An interrupted decision is never handed off: handoff in the interruption branch | `decision_tests::a_decision_pending_at_the_deadline_is_dropped_and_undecided`, `decision_tests::cancellation_while_deciding_drops_the_decision_and_is_undecided`, `decision_tests::cancellation_wins_over_the_deadline_while_the_decision_is_pending` |
| The scope ends before the decision future is destroyed: scope bound first | `teardown::an_allow_verdict_after_a_stop_never_queues_the_request`, `teardown::every_exit_without_a_handoff_ends_the_scope_before_destroying_the_decision`, `teardown::the_request_is_queued_before_the_scope_ends_and_then_the_decision_is_destroyed` |
| The scope is kept until right after `send_request`: dropped before it | `teardown::the_request_is_queued_before_the_scope_ends_and_then_the_decision_is_destroyed` |
| The setup wait reads the gate before every poll: removed | `budget::a_stalled_setup_polled_without_budget_still_stops` |
| The setup wait reads the connect deadline before every poll: removed | `budget::a_stalled_setup_polled_without_budget_still_stops` |
| The setup wait's read order: connect deadline first | `budget::a_stalled_setup_polled_without_budget_still_stops` |
| The decision is invoked only after setup succeeds: invoked after a setup failure | `budget::a_stalled_setup_polled_without_budget_still_stops`, `setup_still_pending_at_a_stop_never_asks_the_decision`, `setup_that_ends_late_never_asks_the_decision` |
| A setup stop keeps its reason: replaced by the deadline | `budget::a_stalled_setup_polled_without_budget_still_stops`, `setup_still_pending_at_a_stop_never_asks_the_decision` |
| A setup failure keeps its kind: replaced by a plain failure | `budget::a_stalled_setup_polled_without_budget_still_stops`, `setup_still_pending_at_a_stop_never_asks_the_decision`, `setup_that_ends_late_never_asks_the_decision` |
| `send_decided_in` refuses an already-cancelled context first: guard removed | `decided_operation`: `cancellation_is_reported_where_no_exchange_deadline_can_be_derived` |
| The context form reads cancellation afresh through its gate: never cancelled | `decided_operation`: `an_allow_verdict_after_observed_cancellation_is_not_handed_off`, `cancellation_during_the_verdicts_own_poll_is_seen_after_the_verdict`, `cancellation_while_deciding_is_undecided_and_reaches_the_decision_context` |
| Dropping the decision's scope cancels it: not cancelled | `decided_scope`: `dropping_the_exchange_while_deciding_cancels_the_decision_scope`, `the_decision_scope_ends_right_after_an_allowed_request_is_handed_off`, `the_decision_scope_is_cancelled_when_a_refusal_ends_the_exchange`, `the_decision_scope_is_cancelled_when_the_deadline_drops_the_decision` |
| The public entry gives the setup wait the connect deadline: given the exchange deadline (round 14) | `a_starved_setup_through_the_public_entry_ends_at_the_connect_timeout` |
| The caller's response limit reaches the handed-off exchange: a 1 MiB limit passed instead (round 14) | `decided`: `an_allowed_request_keeps_the_callers_response_limit` |
| A failed idle flush ends the connection: the guard's flush reporting success instead (round 14) | `ended::a_connection_whose_idle_flush_fails_while_deciding_is_unsent` |
| A refusal is never handed off, also on an ended connection: handed off only when the connection ended (round 15) | `ended::a_connection_that_ended_while_deciding_is_unsent_not_unknown`, through the count |
| The context form forwards the caller's response limit: a 1 MiB limit passed instead (round 15) | `decided_operation`: `the_context_form_keeps_the_callers_response_limit` |
| Ending the decision scope does not block a descendant's waker that checks the decision context: tokio-util 0.7.19 restored in the manifest and lock, and only this test run (round 15) | `decided_scope`: `ending_the_scope_lets_a_descendant_waker_observe_the_decision_context`, by its 10 s bound |

The three `budget` tests that read an end are
`a_read_that_spends_the_budget_defers_the_decision_until_the_close_is_read`,
`a_spent_budget_defers_the_decision_until_a_delivered_end_is_read` and
`after_the_end_is_read_a_poll_without_budget_still_takes_the_verdict`. The
socket test is `an_end_the_idle_read_returned_leaves_the_allowed_request_unsent`.

Four controls check that the tests also catch defects outside these guards.
Each failed only the tests listed:

| Control | Failing tests |
| --- | --- |
| Round 7's budget-spending yield point restored | `answered::a_decision_already_answered_is_handed_off_with_one_unit_of_budget` |
| Every later decision-phase poll counted as an ended connection | both TLS decision tests |
| `POST ` written to the raw stream after a failed handshake | `before_head`: `failed_tls_handshake_is_not_dispatched_and_sends_no_http` |
| The TLS test server's drain without its buffered start | `tls_decision_tests::the_drain_counts_plaintext_decrypted_before_it_starts` |

## HTTP process smoke test

```sh
python3 scripts/check_http_smokes.py
```

The runner builds the HTTP example and owns five loopback process profiles:
normal SIGTERM, SIGINT, deadline, WARN-filtered and WARN-filtered deadline.
They assert readiness, fallback, response envelopes, generated correlation,
completion fields and checked shutdown. The smoke launcher owns its fixture
settings instead of consuming ambient `BATTER_*` values. These are not load,
streaming or external deployment tests.

`batter-axum`'s `observation::interruption` regressions exhaust the request budget
inside one handler poll, before bulkhead work starts, and require a correlated
deadline operation event under both normal and WARN-filtered telemetry. Controls
cover cancellation, custom response retention, single renderer invocation and a
discarded interruption rendering followed by an unrelated application 503.
`observation::stacked_interruption` exercises both split and combined low-level
layers: handler-returned interruption and the inner boundary's own deadline or
forced cancellation retain the inner outcome and leave an active outer operation
successful, with one custom render and one HTTP completion. A second matrix
recycles response extensions from both interruption reasons through drain
rejection, deadline, cancellation and handler rendering. It checks that stale
evidence cannot classify the outer operation, the current handler reason wins,
and custom status, headers, body and unrelated extensions survive.
`observation::policy_rendering` recycles both reasons through browser rejection,
liveness, readiness and unmatched-fallback callbacks. It returns each in-process
response through an independent admission, checking successful construction,
one callback and HTTP completion, retained application metadata and envelopes,
and probe-owned status. All four scenarios failed on stale operation evidence
before the private renderer-output contract was enforced.

The core `resolved_value` target exercises every classified-value outcome,
redaction, refusal before work, inert unpolled callbacks, borrowed/non-`Send`
values, `Send` preservation, panic propagation, child cancellation, one metric
per completion, and abandoned work/resolver captures plus nested span destruction
under the first-poll dispatcher. Rustdoc rejects a dropped-with-value variant.

## Typed settings verification

Core settings and reference configuration tests cover bounded explicit sources,
native constructors, invalid/non-Unicode values, secret exclusion and hostile
ambient environment. Applications still own their settings schema.

## Reference metrics export

The OTLP package tests use a local collector and protected service completion to
exercise bounded export, final collection, retained failures and cleanup order.
The reference package's opt-in metrics cases are compiled by the matrix; its
database-backed export cases run only in the explicit reference live suite.

## Native lifecycle and offline retirement acceptance

Core managed-component tests and Runledger adapter tests distinguish inert
preparation, native initialization, readiness, stop clocks and complete
settlement. Offline definition retirement remains a separate administrative
operation; queued work does not inherit a request's deadline or cancellation.

### Protected startup consumer process cases

The reference live inventory covers SIGTERM/SIGINT during schema work and
startup owner/waiter loss. Its offline acquisition and executable controls cover
signals during a withheld connection handshake and actual binary startup.
They assert acknowledged phase boundaries and retained cleanup outcomes;
watchdog termination cannot count as successful shutdown.

## Native Runledger workspace verification

The native packages share local SQLx dependencies. Workspace and consumer
checks reject duplicate/remote foundation sources and reversed ownership;
native PostgreSQL tests retain their own Docker support. See
[native package guidance](../runledger/AGENTS.md).

## Runledger standalone sources and cache maintenance

[check_runledger_consumer.py](../scripts/check_runledger_consumer.py) builds an
independent native consumer from a Git-free source copy.
[refresh_runledger_sqlx.py](../scripts/refresh_runledger_sqlx.py) owns native
offline query-cache refresh; it requires an explicitly provisioned database.
Graph and tool controls run in the ordinary matrix.

## Single-dependency facade consumer

[check_single_facade_consumer.py](../scripts/check_single_facade_consumer.py)
builds the [external sources](../consumers/README.md) from temporary manifests
declaring only `batter`. It checks feature reachability, native type identity and
protected composition. The consumer owns a disposable PostgreSQL container and
runs in its own matrix batch. This is executable adoption evidence, not a
population-wide agent-usability result.

## Native Runlimit workspace verification

Native tests cover policy validation, bounded memory behavior, PostgreSQL
storage and transport. The matrix includes default-feature tests, among them
the corrupt-state test, which evaluates the same way in every build profile;
graph/consumer checks reject unwanted dependencies. Adapter tests cover quota-before-work, authenticated attempts and
registered expiry maintenance. See [native guidance](../runlimit/AGENTS.md).

## Enqueue-intent reconciliation

Native `intent_reconciliation` and `grants` tests exercise exact scope,
restricted reads, own-write visibility, rejection rollback, concurrent
promotion/retention and a dropped COMMIT acknowledgement. Compile-fail rustdoc
keeps removed pool getters unavailable. Observed absence does not prove remote rollback.

## Limits of current coverage

Builds, unit tests, loopback transports, native Docker tests and external live
suites provide different evidence. No passing suite proves arbitrary remote
effects, general task preemption, detached-descendant termination or exhaustive
race coverage. Handler-panic recovery and comprehensive RFC/OpenAPI conformance
are not implemented guarantees.

The outbound wire suites use loopback and controlled I/O. Production platform
verification rejects self-signed certificates, but public-CA acceptance is
untested. DNS/setup failure behavior, operating-system scheduling and blocking
certificate verification retain the limits recorded in the
[outbound contract](guarantees.md#outbound-provider-exchange).

Use [status](status.md#limits-of-current-evidence) and the owning Bead for actual
execution scope. Missing database prerequisites must fail explicitly, and a
runner-control pass must never be reported as an executed live suite.

## Reporting convention

Record the command, revision, toolchain, lockfile hash, platform, result and
skipped prerequisites in the owning Bead. Source inspection is not a passing
test, a successful build is not an operational audit, and a local timeout does
not establish database rollback or provider non-dispatch.

The `batter-f9kq.8` exchange refactor retains these interruption and settlement
regressions. The committed-fence case now drives the actual production work and
exchange, withholding acknowledgement after its real fence transaction commits;
it no longer sets a recovery marker independently. Other probes observe admission
and fence state read-only. Native handler tests cover the private driver's ready,
work, ordinary-finalization and late-settlement paths, including callback
construction, polling and destruction failures. Execution results belong to the
owning Bead; no new fresh-agent usability evaluation is claimed.
