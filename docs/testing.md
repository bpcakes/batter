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

The script owns the complete local sequence: formatting, file budgets, eight
Clippy configurations, seven test-matrix parts, rustdoc with warnings denied and
all five HTTP smoke profiles. The four flags Clippy configurations cover the bare
`batter-flags-core` and `batter-flags` declared-only, with `postgres` and with
`axum,runledger`. It fails on any unsuccessful command and preserves
the Cargo-generated lockfile. Do not repeat a successful matrix unless later
changes or environment differences invalidate its result. Record outcomes and
limitations in the owning Bead. Backend changes require the complete run.

Run it from a foreground shell. A background job in a non-interactive POSIX shell
can inherit ignored SIGINT/SIGQUIT dispositions, breaking the signal tests; reset
them to defaults before exec if a background launch is necessary.

The standalone [at-rest portability gate](../scripts/check-batter-at-rest-portability.sh)
runs separately in CI. Hosted Rust job selection belongs to
[ci_plan.py](../scripts/ci_plan.py); a planner failure selects the full run.
The native Runlimit and flags PostgreSQL jobs run only when their packages'
local closures, a Rust source those closures load by `#[path]` or a literal
`include!`-family macro from elsewhere (such as `test-support/process/`), or a
workspace-wide input change; if either job's inputs cannot be established,
every job runs and no earlier verification is reused. Manual dispatch runs
both.
Weekly CI checks floating stable. A workflow definition is not evidence that it ran.

<a id="verification-commands"></a>

### Focused commands

```sh
python3 scripts/test_matrix.py workspace
python3 scripts/test_matrix.py no-default-features
python3 scripts/test_matrix.py doctests
python3 scripts/test_matrix.py consumers
python3 scripts/test_matrix.py runlimit
python3 scripts/test_matrix.py flags
python3 scripts/test_matrix.py scripts
cargo fmt --all -- --check
bash scripts/check_file_budget.sh
python3 -m unittest discover -s scripts -p 'test_*.py' -v
```

Use a focused part while developing; it does not replace a required complete run.

| Matrix part | Scope |
| --- | --- |
| `workspace` | All-feature workspace tests, reference-runner controls, hostile configuration and optimized adapter future-size tests. |
| `no-default-features` | Minimal core/facade, standalone outbound leaf, the shipped outbound example without dev-only reqwest features, and declared-only `batter-flags`. |
| `doctests` | Workspace all-feature rustdoc examples, including compilation failures for invalid compositions. |
| `consumers` | Facade feature checks, native/source-copy consumers and graph/tool controls. |
| `runlimit` | Native default-feature tests, which include the profile-independent corrupt-state test, and workspace graph checks. |
| `flags` | The flags store and operator command with default features, the bare `batter-flags-core` without `serde`, and the [flags workspace checker](../scripts/check_flags_workspace.py). |
| `scripts` | Bounded process, smoke, live-runner, consumer and flags graph controls. |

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
| Flag catalogs, snapshots, evaluation, pins and invariants | [Flags core tests](../crates/batter-flags-core/tests/). |
| Declared mode, gates, control-plane loader and last-good file | [Flags tests](../crates/batter-flags/tests/) and in-crate loader tests; ignored `control_plane_live`, `invariants_live` and `jobs_live`. |
| Flags store and operator command | [Store tests](../crates/batter-flags-postgres/tests/), [command tests](../crates/batter-flags-cli/tests/), and facade `flags_live` and `grants_live`. |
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

## Flags offline suites

The workspace part (`cargo test --workspace --all-features --all-targets`) runs
every offline flags target; the `no-default-features` part's `flags-declared`
command also runs `batter-flags` with no optional package (`cargo test -p
batter-flags --no-default-features --features test-support --locked`), which
guards the declared-only build. `test-support` adds no package; the
`TestFlags` targets name it in `required-features`, because a dependency of
`batter-flags` on itself would break the flags graph rule. `batter-flags-core` targets: catalog
build, rules and queries, relations, handles and handle checks, digests,
manifest and manifest decoding, snapshots, state encoding, revisions,
resolutions, authority and published records, evaluation, governance, kill
switch, gates, invariants and invariant governance, pins, pin refusal, pin
serialization, events, event levels and events with pins. `batter-flags`
targets: the declared literals, rules, revisions, redaction (its child
re-executes the test binary with a cleared environment), events and
invariants, the test flags and their errors, auto traits, grants and HTTP; its
in-crate tests cover the reader, flags, declared mode, the jobs and periodic
gates, the last-good file and the control-plane loader over a scripted source
in paused time. `batter-flags-postgres` and `batter-flags-cli` run their offline
tests and leave the live ones ignored. The evaluation hot path has an ignored
micro-benchmark whose timings are unverified:

```text
cargo test --release -p batter-flags-core --test hot_path -- --ignored --nocapture
```

## Flags control-plane PostgreSQL 18 suites

The flags control plane's live suites are ignored tests against a disposable
PostgreSQL 18 server, which `scripts/verify.sh` does not run. Hosted CI's
`native-flags-postgres` job runs the store, loader and operator-command suites
below against a PostgreSQL 18 service whenever `scripts/ci_plan.py` selects it
(`flags_postgres`, the flags packages' local closure). Its first hosted run
failed on an admin role named `flags` (`batter-jkw6.34`); a later hosted run
passed the store, loader and operator-command suites (`batter-jkw6.28`). `scripts/sqlx_live.py` runs the facade's `flags_live` target and
the `grants_live` flags case; `jobs_live` needs a dedicated database and runs
by hand. Each run is recorded on the owning Bead.

The store's `load`, `preflight` and operator reads refuse a standby before
they read any schema or row: the ignored live unit test
`every_read_and_the_load_refuse_a_standby_before_reading_anything` sets the
store's test-only standby hook on an unmigrated store and asserts `Standby`
from every one, and `SchemaRevision` without it. A session cannot stand in for
a replica, because the read-only snapshot pins `search_path` to
`pg_catalog, pg_temp`. Unverified: no suite runs against a hot standby, so a
real replica's `pg_is_in_recovery()` is not exercised. The schema half of the
same guard is proved live by
`every_read_and_write_refuses_an_unmigrated_store_as_revision_zero`.

```text
# The admin URL of the disposable server; each test leases its own database.
export BATTER_FLAGS_POSTGRES_TEST_DATABASE_URL=postgres://...
cargo test -p batter-flags-postgres -- --ignored
cargo test -p batter-flags --features postgres \
  --test control_plane_live --test invariants_live -- --ignored
cargo test -p batter-flags-cli -- --ignored

# The facade: the ledger shared with Runledger and Runlimit, a write after a
# restore below the fleet, and the exact-role grants of every flags operation.
export BATTER_SQLX_ADMIN_URL=postgres://...
cargo test -p batter --features runledger,runlimit-postgres,flags-postgres \
  --test flags_live --test grants_live -- --ignored --test-threads=1

# The job gate, against a dedicated database it migrates itself.
DATABASE_URL=postgres://.../dedicated cargo test -p batter-flags \
  --features runledger,postgres,test-support --test jobs_live -- --ignored
```

`invariants_live` covers `requires`,
`conflicts`, `both_or_none` and a variant whose required settings the process
lacks, each held and listed in the heartbeat's `held_keys`, and a governed
flag under its engaged switch, served at its code default with
`Layer::Override` and not held (`batter-jkw6.21`); the
store's `relations` suite covers the write-side judgement, refusal and
deferral, and the CLI's `live_writes` suite `--accept-invariant-hold`.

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

### Flags state-protocol regression coverage

`batter-jkw6.36` adds a live store regression for a dropped interrupt sender,
local two-phase interrupt tests, persistence admission tests spanning a timed-out
blocking writer, and registration tests for foreign, unregistered and extracted
pool cleanup. Catalog tests compare policy/ownership ordering and first-error
retention; compile-fail doctests reject repeated set-once policies. The existing
encoding-1 parser cases cover member order, duplicates and missing fields.

The [store revision-guard suite](../crates/batter-flags-postgres/tests/revision_guard.rs)
and [live command tests](../crates/batter-flags-cli/tests/live_writes.rs) cover
two database histories with the same counter. The [concurrent last-good
tests](../crates/batter-flags/src/last_good/persist/tests/concurrent.rs) cover a
delayed first write, replacement by rename with identical bytes, and an
in-place change before retry.
