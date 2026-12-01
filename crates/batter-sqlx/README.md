# batter-sqlx

An independently selected PostgreSQL adapter for SQLx 0.9 and Batter. Version
0.0.1, Rust 1.100.0 minimum, Unix-only, and targeting crates.io. The foundation
does not depend on this package.
Every adapter path requires PostgreSQL 18 or later. `PgSessionProfile::new`
requires a `PgSessionTimeouts` value that declares all four server timeouts.
Use `PgSessionTimeouts::disabled()` only when all four should be `0ms`, since
the profile overrides PostgreSQL startup, role and database settings.

## Owned transactions and snapshots

With an existing operation budget, prefer
`run_atomic_in(&pool, &context, "operation.name", async |scope| ...)`.
For declared database authority, construct `PgProfiledPool` with `pool_in` and use
`run_atomic_profiled_in(&database, &context, "operation.name", ...)` instead.
Use a direct PostgreSQL connection or session pooling so each SQLx connection
keeps one backend session for its lifetime. The profile hooks rely on this
deployment property. Transaction and statement pooling can route the next
command to a different backend after a successful check.
Its pool and atomic work share the owner's immutable profile. All three native
pool hooks are owned by the foundation, including normalization before idle
admission for fast acquisitions. There is no constructor from an arbitrary pool.
Native pool capacity/lifetime settings remain configurable. Application hooks
are replaced, not composed; declare authority through `PgSessionProfile`.
The native pool accessor is a trusted escape hatch, not endpoint attestation.
Native adapters may further restrict schema lists or temporarily tighten timeouts.
It returns `Result<T, OperationError<PgAtomicError<T, E>>>` and retains the entire
native outcome before cancellation/deadline resolution. There is no await
between acknowledged disposition and retention. A confirmed commit cannot be
replaced by a later local timeout; an unobserved commit remains uncertain and
must not be replayed automatically. The callback has exactly the same constrained
SQL capability as `run_atomic`. Dropping the outer future still loses its result.

Use `run_atomic(&pool, async |scope| ...)` for application and library writes
that share one READ COMMITTED transaction. The callback uses
`scope.application(async |sql| ...)` and ordinary SQLx queries through
`sql.executor()`. Outputs are provisional inside the callback; the runner
returns `Ok(T)` only after acknowledged commit. It returns `Rejected(E)` only
after acknowledged rollback. Unconfirmed commit/rollback retain the body output
or rejection with the original cause, under `PgAtomicError::Uncertain` and the
narrow `PgAtomicUncertainty` enum. A lost scope retains the callback result and
the first terminal database cause even if the callback catches it. Dropping a
polled operation records `PgScopeLoss::OperationAbandoned` instead of inventing
a database failure. Later operations return the retained loss without running SQL.
`PgScopeError::Application` is a recovered operation rejection;
`PgScopeError::Terminal(PgScopeFailure)` cannot contain a plain business rejection.

For one consumer error type across the entire workflow, use
`run_atomic_with(&pool, &policy, async |mut scope| ...)` and `scope.sql(...)`.
`PgFailurePolicy<T>` selects an associated `Error` once, so both closures infer
that error and native SQLx `?` uses its ordinary `From<sqlx::Error>` conversion.
The five required policy methods cover begin failure, terminal scope failure,
commit uncertainty, rollback uncertainty, and scope loss after the body. There
are no default uncertainty handlers. The last three receive the provisional
output or rejection with the original cause; a failed scope recovery receives
both application and recovery errors. The policy owns their application meaning
and retention. The runner independently keeps its first loss cause: catching a
mapped error cannot restore work or commit authority. No error cloning, dynamic
error erasure, or second transaction implementation is needed.

`run_atomic_profiled_with` applies the declared profile. With an existing budget,
use `run_atomic_with_in` or `run_atomic_profiled_with_in`; these retain completion
before boundary resolution and return `OperationError<Policy::Error>`, keeping
interruption distinct from an acknowledged disposition. Native Runledger exposes
`run_atomic_with` with the same policy, fixed-error SQL and named intent/queue
methods. Its queue transition still consumes the intent phase. Existing enum-
returning runners remain source compatible. See the policy runner rustdoc for a
complete generic consumer example and `tests/atomic_live/policy.rs` for a concrete
policy that retains each uncertain outcome.

For a single native query, scopes expose `fetch_one`, `fetch_optional`, `fetch_all`
and `execute`. Pass the SQLx query value directly:

```rust,ignore
let row = scope.fetch_one(sqlx::query!(
    "SELECT $1::bigint AS \"value!\"", 42_i64
)).await?;
let value = scope.fetch_one(sqlx::query_scalar!(
    "SELECT 42::bigint AS \"value!\""
)).await?;
```

`PgNativeQuery` is sealed and accepts SQLx0.9 `Query`, `Map` and `QueryScalar`,
including `query!`, `query_as!` and `query_scalar!` results. Macros retain SQLx's
compile-time checking against live or offline metadata. Runtime constructors
produce the same types and remain usable without gaining compile-time checking.
The runtime `sqlx::query_as` function is the exception: it returns `QueryAs`,
which is not accepted; use `sqlx::query(..).try_map(..)` or the `query_as!`
macro for a mapped row type.
Fetch helpers preserve row mapping and decode errors; `fetch_one` retains
`RowNotFound`, `fetch_optional` returns `None`, and `fetch_all` collects a native
in-memory vector. `execute` discards rows and mappers, including mapped/scalar
queries, and returns `PgQueryResult`. Helpers retain the runner's selected
recovery mode, statement counts, first loss cause and provisional-output rules.
They exist on `PgAtomicScope`, `PgPolicyScope` and native Runledger's policy phases.
There is one boxed dispatch future per helper call; SQL and output types are not
erased. Existing closure APIs remain available for multi-query operations.

For independent pooled queries, construct a `PgQueryHandle::within` with the pool,
parent `OperationContext`, positive maximum duration, static operation label and
one `Fn(OperationError<sqlx::Error>) -> E` mapper. All four helpers then return
`Result<_, E>`. The handle owns one parent-clamped deadline across calls; it does
not reset a timeout for each query. Construction and unpolled helper futures do
not acquire a connection. Each call owns acquisition, query and the existing
BEGIN/ROLLBACK pool-return handshake within that budget. Failed or interrupted
work retires its lease. Observed native results survive cleanup failure or
cancellation; interrupted cleanup retires the connection. No observed result
means interruption, never proof of no effect or permission to retry. Pool-return
cleanup resets transaction state, not arbitrary session settings or locks. Use
atomic runners for multi-query transaction disposition. See `PgQueryHandle`
rustdoc for a complete example; native macro cases live in
`tests/atomic_live/{query_helpers,query_pool}.rs`.

### Decision reads before irreversible effects

For the last decision before an irreversible external effect, such as a
provider request, construct `PgDecisionRead::within` with the service's
`PgProfiledPool` (from `pool_in`), the parent `OperationContext`, a positive
maximum and a static operation label, then await exactly one consuming
`fetch_one`, `fetch_optional`, `fetch_all` or `execute` with one sealed native
query value. That one parent-clamped budget bounds acquisition and the
statement. A plain `PgPool` is not accepted: SQLx's release ping does not end a
raw transaction, so a session returned with one open would run the decision
inside it, and a write that `Ok` reported could still roll back. The
profiled pool's library-owned hooks rule that out on a session-affine endpoint. A new session is reset,
configured and verified by `after_connect` before acquisition returns it. An
idle one was admitted only after `after_release` ran that reset (`ROLLBACK`
first) and verification, or after `after_connect` for `min_connections`, and
acquisition verifies it again. The statement therefore starts with no open
transaction, under the verified profile.

The read enforces one SQL command. Before acquiring, it takes the value's bind
arguments. A value whose arguments were already taken through
`sqlx::Execute::take_arguments` would run through SQLx's simple query protocol,
which executes every command in its text, so the read refuses it as
`PgDecisionError::ArgumentsTaken` and sends nothing. Otherwise the value
reaches the connection only through the read's private SQLx executor, which
supplies those arguments, so SQLx sends it through the extended query
protocol, whose Parse admits one command (PostgreSQL refuses more with SQLSTATE
42601 before running any). That executor accepts a result only after PostgreSQL
reports a completed command: a text with none (empty, `;` or only a comment)
gets EmptyQueryResponse, which SQLx ignores, and the read reports
`PgDecisionError::NoCommand` instead of an empty result that would look like a
negative decision. On a new connection SQLx runs its own catalog lookups, as
simple queries, for custom types it has not cached:

- before Parse, by name, for the arguments' own types;
- between Parse and Bind, by OID, for the parameter and result types
  PostgreSQL describes;
- between Parse and Bind, by name, for types nested in composite or array
  arguments, which SQLx checks on every execution, a statement it has prepared
  before included, and looks up only on a cache miss.

A simple query between Parse and Bind destroys an unnamed statement, so the
read requires an enabled statement cache and always prepares a named statement.
It checks the acquired connection after profile verification. A zero-capacity
checkout is retired with `StatementCacheDisabled` before any decision SQL is
sent. The default SQLx cache capacity is sufficient. It never
reuses a value's prepared metadata, so SQLx describes the statement on the
decision connection and its column metadata (names, types and order) is that
connection's, even for a statement prepared under another search path. Query
macros (`query!`, `query_as!`) still read fields at build-time ordinals. For
known types, `try_get_unchecked` skips the runtime SQL type check. Decoding
can fail or yield a wrong value after a type change. List columns in the
expected order and cast explicitly where necessary to keep types compatible.
If the order can vary, project distinct SQL aliases and read decision fields
with `try_get_unique::<bool>(&row, "approved")`. It checks the described type
even for a NULL value. Ordinary SQLx named reads
can select one of several same-named columns even when their values disagree.
The one-command bound is about the decision
statement; SQLx's lookups stay SQLx's own statements. Its lookups by name are
built from the arguments' type metadata, and SQLx 0.9 interpolates array
element type names into them unescaped, in a text that can hold several
commands. A name can be a runtime value (a deserialized `PgTypeInfo`, or one a
custom `Encode::produces` returns), and a quote in it changes that SQL. A
legitimate one breaks the lookup, and a crafted one can add commands that run
on the decision connection before the decision statement executes. That
metadata must therefore be trusted, never built from untrusted input; the read
cannot inspect it, and the defect is SQLx's. The read adds no `BEGIN`,
savepoint or validation statement. In the poll that observes the result, the connection is detached
and dropped for every outcome: it never returns to the pool, no normalization
handshake runs and nothing is awaited after the result. Before each acquisition or statement poll, including the handoff within one
poll of the read, it checks the exact clock and cancellation, so a deadline or
cancellation present when a poll begins wins over a result not yet read, even
within the timer's millisecond rounding; a result observed by a poll that began
in time is returned. All fetch shapes drain the successful response before
running any decoder or mapper. `fetch_one` returns the first row and errors on
zero rows. If the decision requires a unique match, enforce it in SQL or the
schema. Bound multi-row reads in SQL because `fetch_all`
buffers raw rows before constructing its output vector. `PgDecisionError` separates `ArgumentsTaken`,
`Arguments`, `StatementCacheDisabled` and `Acquisition` (decision never sent), `NoCommand` (sent, nothing ran),
`Interrupted` with its reason and `PgDecisionStage` (`Acquisition`: never sent;
`Statement`: may have run and, for a write, committed) and the native
`Statement` failure, whose cause is a diagnostic that does not show whether the
statement ran, all with fixed diagnostics.

The command's own transaction semantics stay with the application. An ordinary
query or DML statement runs in its own implicit transaction, which ends at the
statement's Sync, so `idle_in_transaction_session_timeout` has nothing to end.
`BEGIN` or `START TRANSACTION` leaves a transaction open at Sync.
`CALL` or `DO` can commit or roll back inside the command. The
read cannot observe either: SQLx 0.9 does not expose the transaction status the
server reports after the command, and asking with another statement would await
after the result, so passing such a command is application misuse.

For a point-in-time comparison of table rows, use an ordinary nonlocking
`SELECT`. Under READ COMMITTED it sees the rows as of statement start. Queries
inside a `VOLATILE` function can take fresh snapshots. When a locking read or write waits
for a concurrent updater, PostgreSQL can recheck the newer target row against
other rows from the original snapshot.
For example, a conditional `UPDATE` can affect zero rows even when its
cross-row condition was true both before and after the writer committed.
Use `PgReadOnlySnapshot` when several read-only queries need one MVCC snapshot.

`PgLease::with_connection` and `PgQueryHandle` await a `BEGIN`/`ROLLBACK`
pool-return handshake after their result, and a `with_retiring_connection`
closure can issue several statements or open a transaction, so none of them is
this read. A decision read gives no transaction beyond its statement's implicit
one, no snapshot shared with a later statement, no lock after the statement
ends and no proof about anything awaited after it returns. Each call consumes
one SQLx connection, so it is not for hot read paths. A session pooler may
retain its backend when the client disconnects. Retirement does not
cancel a statement the server is still running. `tests/decision_read.rs`
records wire transcripts with a scripted protocol peer that answers the
profile's statements; the live PostgreSQL cases, including a raw transaction
abandoned on the pool before a decision, drained two-command values, texts
without a command, custom result types on new connections and a statement
prepared under another search path, are in
`tests/atomic_live/decision_{read,table}.rs`; a type declared by name nested in
a composite argument, which SQLx looks up between Parse and Bind, is in
`tests/atomic_live/decision_types.rs`. Every one of these cases runs through
one runner, `decision_case` in `tests/atomic_live/decision_schema.rs`, with the
profile as a parameter. The runner gives the case a schema of its own, named at
random in the test process. After the body, whatever the body did, it closes the
pool and tears the schema down with `DROP SCHEMA ... CASCADE`. The runner's
module states the fixture's boundary. The fixture is test infrastructure: its
teardown and abandonment behaviour has no live tests of its own and is
unverified, while the decision cases exercise its success path on every run.

### Future size and composition depth

`PgLease::acquire`, the four `PgQueryHandle` helpers, the four `PgDecisionRead`
methods and all twelve `run_atomic*` runners heap-allocate their complete
operation once, on first poll. The returned
future holds only its arguments and one pointer, so Axum handlers, finite tasks
and tests compose them at rustc's default recursion limit and test-thread stack
without a crate `recursion_limit`, `RUST_MIN_STACK` or consumer `Box::pin`. On
Rust 1.98.1 (macOS arm64) runners measure 24-64 bytes and a pooled eight-bind
query 376 bytes, unoptimized and optimized alike; an eight-bind decision read
measured 232 bytes on Rust 1.100.0. Before, SQLx's unerased pool
acquisition, copied through each nested boundary, made them 2.6-79 KB and a
quota-protected handler exceeded the default layout-query depth.

Lease acquisition and pooled queries are erased as `dyn Future + Send`. Runners
erase their workflow with its concrete type because stable Rust cannot bound an
`AsyncFnOnce` callback's future by `Send`; `Send` is inferred from the callback as
before. Transaction birth (acquisition, reset, profile and `BEGIN`), shared with
`low_level::PgAtomicTransaction::begin`, is a separate `dyn Send` erasure, so SQLx
acquisition never enters consumer layout or `Send` proofs. Scope helpers and the
manual operation/completion methods stay direct because they run inside an erased
runner or an explicitly manual composition. `probe` and `PgReadOnlySnapshot` are
readiness and inspection paths outside this bound. `tests/future_size.rs` bounds
every canonical future at 1 KiB in both profiles.

Each recoverable application operation owns a private savepoint and validates the original
XID, isolation and access mode. Recoverable errors roll back their savepoint;
terminal failure or cancellation consumes the usable owner even when the body
catches the error or abandons an inner future. There is no await after completion
acknowledgement. Arbitrary SQL and captured external side effects are not a sandbox:
explicit COMMIT can have irreversible effects, but cannot yield canonical success.

For whole-transaction rejection, select `run_atomic_fail_fast_with` (or its
profiled and budgeted variants). Successful `scope.sql` calls run the body and one
validation: two statements for a one-query unprofiled call, three when profiled.
There is one private guard at transaction setup, with no savepoint per successful
call. An ordinary SQL/application error rolls back all prior transaction writes
before returning the original error. Failed recovery, changed transaction identity,
transport loss and abandoned work remain uncertain outcomes handled by the policy.
The guard permits recovery from PostgreSQL's failed-transaction state before
checking original transaction identity; a bare ROLLBACK cannot prove that identity.

The fast runner requires `Error: From<PgScopeRolledBack>`. If the callback catches
a rejection, later SQL is refused and an outer `Ok` becomes this known-rollback
error. The evidence is unforgeable; the original error already belongs to the
callback and need not implement Clone. `scope.recoverable_sql(...)` explicitly
selects a per-operation savepoint when recovery is wanted. It cannot revive a
closed transaction. Application-created savepoints may persist between successful
fast calls; recoverable calls still release nested savepoints with their private
parent. Native Runledger's `run_atomic_fail_fast_with` applies the same behavior
to SQL and named intent/queue operations without changing their phase ordering.

Every atomic and snapshot completion retires its physical connection, including
acknowledged commit/rollback. Acquisition executes ROLLBACK, clears SQLx's statement
cache, and executes DISCARD ALL before BEGIN. This removes inherited settings,
temporary objects, roles and session advisory locks; pool `after_connect` session
customizations are intentionally reset. Do not rely on them for serving authority.
Use `run_atomic_profiled(&pool, &profile, ...)` and
`PgReadOnlySnapshot::inspect_profiled(&pool, &profile, ...)` when role, trusted
schema path, server timeouts or custom tenant settings matter. `PgSessionProfile`
declares login/effective roles and safely quoted trusted schemas, plus explicit
timeouts (`PgSessionTimeouts`) and bound custom settings. `PgSessionProfile::new`
takes a validated `PgSessionTimeouts` constructed with `PgSessionTimeouts::new`
(statement, lock, idle-in-transaction and total-transaction timeouts together)
or `PgSessionTimeouts::disabled()` when all four are intentionally disabled.
Every duration must be exact whole milliseconds in `0..=i32::MAX`; zero explicitly
disables that timeout, including over nonzero inherited defaults. Setup is library-owned, runs
after reset and before BEGIN, and is verified before application work. Atomic
scope boundaries and snapshot cleanup revalidate the retained profile. It is a
policy declaration, not a permanent authority witness or privilege sandbox.
The declared login must match the connection's `session_user`; a valid effective
role and its permissions cannot substitute for that identity. A mismatch rejects
setup before protected atomic or snapshot callbacks run.

Profile validation reads roles, the login's current permission to SET the
effective role, path, every declared schema/timeout/setting and
atomic continuity in one SQL statement. Successful recoverable operations validate
once after the body, then await RELEASE without another validation. Unprofiled
operations omit the opening check because the opaque owner has run no arbitrary
SQL since birth or its previous validation. Profiled operations retain an opening
check: schema existence and USAGE can change from another session while idle.
Each declared schema uses a name-index-eligible catalog lookup; missing or
unusable schemas still fail validation.
A successful one-query operation therefore executes four statements unprofiled
or five profiled, excluding acquisition/setup and final transaction completion.
Recovery still rolls back and releases the private savepoint before revalidation;
commit and rollback still validate immediately before their completion command.
These are statement counts, not latency or server-resource bounds.

`DISCARD ALL` removes later session `SET` customizations; it does not erase
startup defaults, which `PgSessionProfile` then explicitly overrides with all
four declared timeout values. All three pool hooks remain library-owned: a
session is reset and verified when it connects and before it is admitted idle,
and acquisition verifies that idle session against the policy without resetting
it again. Role SET permission, schema USAGE and custom-parameter SET authority can
change externally while idle; ordinary acquisition rejects that drift. Declared
custom settings are reassigned their current values in one native batch before
verification, preserving PostgreSQL permission and extension check-hook semantics
without restoring declared values over drift. Native `try_acquire`/`try_begin` still
skip acquisition hooks and rely on normalization before idle admission. Neither
path fences later privilege changes or withdraws an already held lease.

Setup first executes native `SET ROLE`, so both `set_config` function EXECUTE
and parameter assignment permissions belong to the effective role even when
the login does not inherit them. The remaining settings use parallel name/value
arrays in declaration order. Query width and bind count do not grow with
custom-setting count; no new construction limit is imposed. Reset uses five
policy SQL statements;
ordinary idle acquisition uses one verification, plus one batched native assignment
check when custom settings are declared, regardless of their count. It does not
clear the statement cache. SQLx statement preparation,
cache synchronization and native ping are separate protocol work, so these counts
are not network-round-trip or latency measurements.

`PgSessionProfile` requires PostgreSQL 18 or later. Unsupported settings fail setup
before application access, even when the value is zero; they are never silently
skipped. Native verification uses PostgreSQL 18. Idle-in-transaction timeout bounds each idle
interval, while transaction timeout bounds the whole transaction and terminates
the session; prepared transactions are excluded. A nonzero transaction timeout
shorter than or equal to statement/idle timeout takes precedence. Choosing these
values is application policy. Server termination does not cancel a pending Rust
callback or release a held local pool lease. Use `run_atomic_profiled_in` with an
`OperationContext` for cooperative local deadlines; non-yielding work and commit
ambiguity retain their existing limits. SQL can change settings between checks.
Only include schemas whose object creators you trust. Application-specific
provisioning and required grants remain downstream; no role/schema is created.
Setting names are ASCII-lowercased before validation; case-variant duplicates
are rejected, and values remain unchanged. Public `reset_and_apply` errors use
`sqlx::Error::Configuration` containing `SqlxFailure`: default Debug/Display and
SQLx pool-hook error logs omit native contents. Deliberate payload downcasting,
`native()` and error-source inspection retain the original cause. This boundary
does not redact error-chain reporters, independent SQLx query/notice logging or
PostgreSQL server logs; configure those separately.
Failed or cancelled reset/setup retires the connection. Retirement releases
local pool capacity, not synchronous proof of backend termination.

`PgReadOnlySnapshot::inspect(&pool, async |sql| ...)` owns a REPEATABLE READ READ
ONLY transaction and passes the distinct `PgReadOnlySql` capability. A helper
requiring `PgScopedSql` or `PgExecutor` cannot accept it. Arbitrary SQL text is
still checked by PostgreSQL. Inspection errors produce a clean `Inspection(E)`
only after rollback to the original private guard, guard release, characteristic
validation and acknowledged outer rollback. Boundary loss retains both causes.

The snapshot establishes no SELECT before the inspector, allowing it to lock
authoritative objects before its first snapshot query. Qualify authoritative names;
the unprofiled local search path is `pg_catalog, pg_temp`. Profiled inspection
uses the explicitly declared path. Catalog cache functions may not
obey MVCC; use direct catalog reads and appropriate DDL locks.

`low_level::PgAtomicTransaction` is the exceptional consuming-owner API. It leaves
provisional-output/completion pairing with the caller and is not the canonical
consumer path. Both APIs target PostgreSQL 18. Bound the entire workflow with an
OperationContext when required. Cancellation returns no result and does not
prove rollback; process death or deliberately forgotten values remain outside
local destruction guarantees.

## Low-level session operations (not transaction workflows)

`PgLease::acquire(&pool, &context)` bounds acquisition using the existing operation
budget. Move the lease into the bounded operation future and run its work through
`lease.with_connection(async |session| ...)`: after application work returns
`Ok`, Batter runs an idle-state handshake ending in `ROLLBACK` on that exact
physical connection and returns it to the pool only when the final rollback
succeeds. The handshake opens and rolls back an empty transaction when already
idle, avoiding PostgreSQL's outside-transaction warning. `Err`,
failed or interrupted cleanup, unwinding and application interruption retire it.
There is no direct pool-return call, so an interrupted query can never be followed
by pool return. Work that must retire for every outcome uses the consuming
`lease.with_retiring_connection(async |session| ...)` path. Both closures receive
an opaque `PgSession`: `session.executor()` runs native SQL, but there is no
`session.begin()` or public `PgTransaction`. Use `run_atomic` for application
transactions; only `low_level::PgAtomicTransaction` offers exceptional manual
ownership. The session does not implement `DerefMut` or `AsMut`, so application
code cannot replace the physical connection before disposition. Low-level
session results are not transaction evidence. Native execution permits raw transaction
control such as `BEGIN`; the same-connection `ROLLBACK` closes both open and
failed raw transactions before the private pool-return proof can exist. It does
not reset arbitrary session settings, session advisory locks or prepared
transactions. See the crate rustdoc for compiling and compile-fail examples of
both paths.

Retirement releases local pool accounting. It does **not** acknowledge remote
cancellation, rollback, or server-session disappearance. Interrupted SQL can
retain server locks after local drop, and detached sessions can exceed the
pool's `max_connections` and outlive `Pool::close`. Applications own remote
outcome reconciliation and server-side resource policy. Ordinary successful
return is SQLx's asynchronous health-check path, not an immediate reuse promise.

`probe(&pool, &context)` performs SELECT 1 with acquisition and query sharing the
total budget. Reserve cleanup first, then use
`pool_in(slot, PgPoolOptions, PgConnectOptions, profile)?` to construct a lazy
`PgProfiledPool` with mandatory reset hooks
whose awaited close hook is registered before the pool is returned. This return
does not establish connectivity or readiness, and native minimum-connection
maintenance may begin during construction. Release checkouts and join dependent
work before cleanup expects `Pool::close` to complete.
`RunledgerDatabase::from_profiled(database.clone())?` shares this pool without
another connection budget or finalizer. It rejects fallback schemas; application
SQL and Runledger must use the same role/profile to share. Native standalone
construction lives in `low_level::{connect_profiled_pool, connect_profiled_pool_lazy}`
and requires caller-owned teardown. No canonical unregistered constructor remains.


`low_level::register_pool_close(&mut supervisor, name, &pool)` remains the lower-level path
for externally owned pools and registers native closure in existing explicit
LIFO cleanup. It does not close on registration failure; the caller retains the
pool and must await teardown. The facade-owned
[`owned_pool`](../batter/examples/owned_pool.rs) example composes `pool_in` with a finite
`Command`; the runnable [PostgreSQL lifecycle
example](../../examples/postgres-lifecycle/README.md) and the reference root use
`pool_in` inside protected service startup, and the reference retirement command
uses `low_level::pool_in` on a finite `CommandScope` slot to preserve its
application-owned physical-session guard.

`SqlxFailure` retains the original SQLx cause with fixed Debug/Display.
`FailureClass` classifies native variants, never error strings, and grants no
replay permission. Trusted source-chain inspection can still disclose native
contents. SQLx logging and Rust panic-hook output remain application-owned.
Transaction commit uncertainty stays separate from operation interruption;
neither pool retirement nor an I/O error proves a write did not commit.

No database provisioning, repository abstraction or automatic replay is supplied.
Select TLS through native SQLx features in the consumer.

## Read-only schema and authority verification

The optional `verification` module provides a generic PostgreSQL 18 catalog
check through an owned lease from the actual serving pool:

```rust,no_run
use batter_sqlx::verification::{
    AllowedPrivilege, AuthorityPolicyBuilder, DatabasePolicy, DiscoveryDefaults, DiscoveryScope,
    Identifier, MigrationExpectation, RequiredPrivilege,
    MigrationPolicy, ObjectPrivilege, PublicGrant, PublicObject, QualifiedName,
    RelationPolicy, SchemaPolicy, VerificationPlan, verify,
};

# async fn check(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext) -> Result<(), Box<dyn std::error::Error>> {
let ledger = QualifiedName::new("app", "_sqlx_migrations")?;
let migration = MigrationPolicy::new(
    ledger.clone(),
    vec![MigrationExpectation::new(1, vec![0; 48])],
)?;
let authority = AuthorityPolicyBuilder {
    discovery: DiscoveryScope::Schemas(vec![Identifier::new("app")?]),
    defaults: DiscoveryDefaults {
        allow_row_type_public_usage: true,
        ..DiscoveryDefaults::default()
    },
    required_privileges: vec![
        RequiredPrivilege {
            object: PublicObject::Relation(ledger.clone()),
            privilege: ObjectPrivilege::Select,
        },
        RequiredPrivilege {
            object: PublicObject::Schema(Identifier::new("app")?),
            privilege: ObjectPrivilege::Usage,
        },
    ],
    relations: vec![RelationPolicy {
        relation: ledger,
        privileges: vec![AllowedPrivilege::privilege(ObjectPrivilege::Select)],
        columns: Vec::new(),
        allow_owner: false,
        allow_row_type_public_usage: true,
    }],
    schemas: vec![SchemaPolicy {
        schema: batter_sqlx::verification::Identifier::new("app")?,
        privileges: vec![AllowedPrivilege::privilege(ObjectPrivilege::Usage)],
        allow_owner: false,
    }],
    database: DatabasePolicy {
        privileges: vec![
            AllowedPrivilege::privilege(ObjectPrivilege::Connect),
            AllowedPrivilege::privilege(ObjectPrivilege::Temporary),
        ],
        allow_owner: false,
    },
    public_grants: vec![
        PublicGrant {
            object: PublicObject::Database,
            privilege: AllowedPrivilege::privilege(ObjectPrivilege::Connect),
        },
        PublicGrant {
            object: PublicObject::Database,
            privilege: AllowedPrivilege::privilege(ObjectPrivilege::Temporary),
        },
    ],
    ..AuthorityPolicyBuilder::default()
}.build()?;
let plan = VerificationPlan::migrations(&migration).with_authority(&authority)?;
let report = verify(pool, context, plan).await?;
if !report.is_within_declared_policy() {
    // Inspect structured findings and choose the application's readiness path.
}
# Ok(()) }
```

`verify(pool, context, plan)` owns acquisition, transaction reset, inspection,
rollback and lease disposition under the supplied `OperationContext`. It clears
residual raw transaction state only on its newly acquired checkout. Separate
application transactions are never borrowed. It preserves serving identity and
session options, uses a trusted transaction-local search path for catalog SQL,
and recovers the authenticated login transaction-locally for the
excess-authority audit, and uses the entry current role for required privileges
and query visibility. Only acknowledged rollback and completed operation permit
pool return; failure or interruption retires the client lease. This does not
acknowledge server-session termination.

Before its first snapshot-taking query, the verifier locks the ledger and its
existing descendants in ACCESS SHARE mode. A ledger participating in inheritance
in the captured snapshot returns Incomplete/InheritedMigrationLedgers through
combined and migration-only verification. Supported standalone ledgers are read
with ONLY: a late attachment cannot inject rows through a newer planner view of
inheritance. Ordinary row writes remain possible; DDL conflicting with the held
locks waits until rollback. RLS-enabled ledgers are findings, and `row_security = off` requests an
error if a read would filter rows. This is not an RLS bypass. The verifier never
runs DDL, takes a migrator advisory lock, repairs grants or terminates a backend.
A snapshot describes its observed state, not future connections or grants.

Use `verify_migrations(pool, context, migration_policy)` for a separate schema
stage, including setup credentials, and `verify_authority(pool, context,
authority_policy)` for a serving-role stage. These share the same owned executor
and report only their inspected surfaces. Authority-only inspection can report a
missing required ledger SELECT privilege without trying to read that ledger.

`AuthorityPolicyBuilder::required_privileges` states what the current role must already
have through direct, PUBLIC or INHERIT grants. SET/ADMIN potential counts only
for the excess-authority audit. Schema USAGE and each needed relation, column or
routine privilege are independent requirements. These are catalog capabilities,
not proof of RLS-visible rows, function bodies or accepted parameter values.

`DiscoveryScope::Schemas` and `UserSchemas` inspect unlisted supported objects
within the chosen scope. Per-kind `DiscoveryDefaults` allow ordinary privileges
without allowing ownership or grant options implicitly. Exact object policies
replace role defaults; exact `PublicAllowance` entries replace PUBLIC defaults,
including an empty explicit deny. An exact PUBLIC relation declaration (either
`PublicGrant` or `PublicAllowance`) also suppresses PUBLIC column defaults for
that relation. Explicit column declarations remain exceptions. A permitted
whole-table privilege still supplies the corresponding column privilege; a
column deny cannot subtract a permitted whole-table grant. Required-policy
validation and discovery use this same precedence. Invoker and definer routine defaults are
separate. Keep application grant manifests as data and add exact exceptions
there; do not duplicate the generic ACL evaluator downstream.

Builder collections have two deliberate duplicate contracts. Set-like schema,
role, and required-surface collections, identical privilege atoms, and identical
legacy `PublicGrant` atoms normalize to one canonical entry. Keyed object
policies, column policies, exact `PublicAllowance` entries, and required
object/privilege pairs reject duplicates; repeated privilege atoms that disagree
about grant option also fail. Tables, views, materialized views, foreign tables,
and column parents are relation identities, while sequences are sequence
identities. One schema-qualified name cannot declare both kinds. If the database
later exposes the opposite kind for a valid declaration, verification retains
the ordinary missing-object or missing-privilege finding and evaluates the observed object with its own
discovery defaults. Catalog drift is not reclassified as invalid policy input.
The private catalog-evaluation policy is assembled during the same cooperative
catalog traversal: each selected schema, relation, column, type and routine
identity is checked once before its already-normalized defaults are appended.
It is not sent back through the external draft compiler for a global sort and
second structural-index pass.

For the common exact-role case, `ExactRoleManifest` owns that application data
in grouped Rust declarations and compiles it into the same low-level
`AuthorityPolicy`. `RequiredAndProvisioned` privileges also enter an inert,
normalized `GrantPlan`; `AllowedOnly` privileges, discovery defaults, ownership
allowances and grant-option ceilings never produce SQL. PUBLIC delivery is an
exact verification allowance, not a provisioning instruction. The pure renderer
requires validated role/database identifiers, quotes every identifier component,
uses `ON ROUTINE` for structural overload identities, and emits only role-targeted
`GRANT` statements. It rejects PostgreSQL's special PUBLIC/NONE spellings and
reserved `pg_` role namespace case-insensitively. PUBLIC delivery defaults to
deny, so applications retaining PostgreSQL's built-in PUBLIC defaults must opt
in for each exact declaration. A column group requires a relation group for the
same parent so relation ownership, row-type and PUBLIC policy are explicit. It
also rejects a column PUBLIC deny paired with the same parent-relation PUBLIC
allowance because a table privilege already reaches that column. It never
connects, creates roles, revokes authority, wraps a transaction or executes the
output. Applications still own exact object choices, role membership and
selection, transaction wrapping, any global PUBLIC revocation and explicit
operator execution.

```rust
use batter_sqlx::verification::{
    AuthorityAllowance, DeclarationPurpose, DiscoveryScope, ExactRoleManifest, Identifier,
    ObjectPrivilege, QualifiedName, RelationGrantGroup,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut manifest = ExactRoleManifest::new(
        Identifier::new("service")?,
        DiscoveryScope::Declared,
    )?;
    manifest.add_relations(
        RelationGrantGroup::new(
            [QualifiedName::new("service", "records")?],
            [ObjectPrivilege::Select],
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .row_type_public_usage(AuthorityAllowance::Allow),
    )?;
    let compiled = manifest.compile()?;
    let sql = compiled
        .grant_plan()
        .render(&Identifier::new("service_reader")?, None)?;
    assert_eq!(
        sql,
        "GRANT SELECT ON TABLE \"service\".\"records\" TO \"service_reader\";\n"
    );
    Ok(())
}
```

PostgreSQL ordinary table row types grant PUBLIC USAGE by default. The example
opts into that observed default explicitly; omit the builder call only when the
application expects the verifier to require its revocation.

The supported authorization model is PostgreSQL 18 catalog ACLs, ownership,
listed role attributes/predefined capabilities, and bounded role reachability
for the selected object kinds. Ordinary persistent and unlogged objects are
included. Temporary namespaces and their objects are explicitly unsupported:
selecting `pg_temp`, `pg_temp_*` or `pg_toast_temp_*`, including through PUBLIC,
required privileges, discovery, a migration ledger or routine argument type,
returns `Incomplete` with `UnsupportedSurface::TemporaryNamespaces`. All three
entrypoints reject that inspection before ledger locking or ACL comparison;
no partial supported-surface claim or incorrect missing-privilege finding is
returned. `UserSchemas` retains its documented exclusion of system schemas.

Required and excess authority are evaluated from the same captured catalog
snapshot. PostgreSQL's native `has_*_privilege` inquiry functions can observe a
later concurrent grant through catalog caches even within REPEATABLE READ;
they are differential test references on stable fixtures, not replacements for
snapshot evaluation. Unsupported execution protocols (routine bodies, RLS-visible
rows, extensions and other listed surfaces) remain outside the verdict. New
coverage needs an explicit semantic rule and native differential evidence;
matching an object's catalog shape alone does not establish support.

Discovery retains dependent array and multirange identities, including when a
multirange's source range lives outside the selected schemas. Type loading
resolves and shares the source ACL separately; an exact policy on one alias
still applies to that alias. Finding object names quote schema, object and
column components individually, and declared routines use
`RoutineSignature::as_str()`. Security-definer configuration findings instead
append `#<oid>` to the quoted schema and routine name; that identity distinguishes
overloads within the captured snapshot and is not stable across object recreation.
Do not construct expected finding names with unquoted dot concatenation.

A caller can explicitly permit successful later migrations (`AllowSuccessful`
requires a nonempty required set and strictly later versions). The reader caps
ledger rows at 10,000 and materializes at most 1,024 checksum bytes per row plus
bounded mismatch bookkeeping. A larger ledger is a `MigrationLedgerLimit`
violation; an oversized checksum cannot match a validated expectation. Each
catalog query, including expanded ACL rows, accepts at most 10,000 rows; a
10,001st sentinel or parameter name over 1,024 bytes returns `CatalogCapacity`
instead of a partial report. Role, membership and explicit parameter ACL limits
are cluster-wide: unrelated catalog growth can reject verification for a small
policy too. These bound retained catalog inputs, not PostgreSQL
execution memory or non-yielding client work. Server timeouts remain in force.

Authority input is limited to 10,000 entries including nested columns,
arguments and allowances, and at most 32 entries per privilege list
(`PolicyError::AuthorityCapacity`). Captured evaluation uses one shared budget
and yields every 64 object/role visits. More than one million visits, 100,000
findings, or 16 MiB of finding payload (struct sizes and object/subject string
bytes) returns `EvaluationCapacity`; it never returns a partial policy pass.
Catalog-default expansion participates in those checkpoints and has no
post-traversal generated-policy canonicalization phase.
Ordinary object ACL evaluation considers actual reachable grantees, the owner
and active superusers instead of visiting every reachable role per object.
Parameter context defaults still require active-role evaluation. These are
cooperative work limits, not hard wall-clock, allocator or destruction bounds.
Manifest retention, raw grouped expansion and the generated low-level policy are
bounded separately. Generated exact PUBLIC overrides and required-privilege rows
count toward the policy's 10,000-entry limit, so fitting the retained-declaration
limit alone does not guarantee that compilation fits the generated-policy limit.

The owned checkout always receives an acknowledged `ROLLBACK` before its new
transaction. With an idle checkout PostgreSQL emits the expected warning
"there is no transaction in progress" on SQLx's `sqlx::postgres::notice` target.
SQLx 0.9's public transaction check sees managed depth, so it cannot safely
replace this reset for abandoned raw transactions. The verifier preserves the
native notice; it does not suppress other warnings or change the subscriber.

`VerificationReport::supported()` names the ACL and role surfaces evaluated for
the declared or discovered objects; `unsupported()` names bounded classes that are disclosed
but not inferred. Add `RequiredSurface` values to
`AuthorityPolicyBuilder::required_surfaces` when an application needs an unsupported
surface to make the report `Incomplete`; a compiled policy exposes the selection
through `AuthorityPolicy::required_surfaces()`. Merely allowing a routine ACL does not
request a proof of its SECURITY DEFINER body or stored settings. Extension-owned
objects still have their declared ACLs inspected; extension membership and
upgrade semantics remain unsupported.

The runnable `verification` example requires an explicit migration boundary:
set `BATTER_VERIFY_REQUIRED_VERSION` and
`BATTER_VERIFY_REQUIRED_CHECKSUM_HEX` (even-length hexadecimal bytes). It builds
a protected compiled-role request and exact SQLx 0.9 ledger manifest.
The retired `BATTER_VERIFY_ALLOW_LATER` flag is rejected rather than silently
weakening or misrepresenting that one-entry exact manifest; complete
multi-migration example input remains tracked separately.
Set `BATTER_VERIFY_DELIBERATE_VIOLATION=1` to remove the ledger SELECT allowance
and exercise the non-success path against the same database. Owner and
superuser allowances are opt-in environment flags, not hidden defaults.
Connection establishment and the complete verification transaction share one
30-second `OperationContext`; interruption retires the verifier-owned lease.

### Protected SQLx, schema, and ownership requests

`SqlxMigrationManifest` opts into the SQLx 0.9 ledger contract: exactly six
non-dropped, non-null `pg_catalog` columns and one primary key containing only
`version`. `Exact` requires the complete successful version/checksum set.
`InstalledSubset` permits an absent ledger or any set-membership subset of the
expected successful rows; it is intentionally not prefix matching. Both modes
retain the 10,000-row and 1,024-byte checksum bounds, ACCESS SHARE locking,
inheritance rejection, `ONLY` reads, and RLS detection. A relation visible in
the captured snapshot after an absent-name lock attempt, or one that replaces a
locked relation after its schema is renamed, is incomplete rather than inspected
without a lock. A later commit remains outside that historical snapshot. Batter proves the
relation visible by the requested name carries its backend's pre-snapshot lock;
it does not choose migrations or run a migrator.

`SchemaInspectionPolicy` independently selects explicit schemas and requires
exactly one stored `search_path=...` entry on every SECURITY DEFINER routine in
them, including ungranted and trigger routines. `canonical` selects the exact
`search_path=pg_catalog, pg_temp` representation. Other stored settings are
accepted subject to the same fail-closed row, entry-size, and aggregate retained-
byte bounds. Every selected schema must exist; an absent name is a structured
missing-object violation, not an empty successful scope. Equivalent whitespace,
quoting, order, or extra path entries are not normalized. This verifies catalog
configuration, not routine bodies, trigger behavior, or future DDL.

Call `ExactRoleManifest::database_ownership(AuthorityAllowance::Deny)` before compiling
to reject current-database ownership held by the authenticated login or a role
reachable through the verifier's INHERIT/SET/ADMIN capability graph. The check
uses the current database owner and database-local `pg_shdepend` owner records,
retains class/object/subobject addresses, excludes structurally valid non-owner
role dependencies and unreachable well-formed owners before the bound, and
returns incomplete for unknown, malformed, impossible, or missing-role record
forms or a bounded relevant catalog overflow. Database ownership, membership
endpoints, owner records, and the required `pg_database_owner` role must all
resolve in the same bounded role snapshot. Because
PostgreSQL omits ordinary dependency records for pinned roles,
a capability-reachable superuser or predefined role other than the implicit
`pg_database_owner` also makes this ownership-specific conclusion incomplete.
PostgreSQL 18 forbids stored memberships into or out of `pg_database_owner`;
if such a row is nevertheless observed, the ownership catalog is incomplete
rather than being interpreted as the implicit current-owner edge.
It does not inspect other databases or grant application-specific ownership
exceptions.

`verify_sqlx_migrations`, `verify_exact_role`, and non-empty `VerificationPlan`
composition reuse the same executor, lease, snapshot, rollback, and retirement
contract as the focused entrypoints. A plan starts from an authority, migration,
SQLx manifest, exact role, schema-inspection or managed-object constructor and
rejects a second component of the same semantic kind. `AuthorityPolicyBuilder` is mutable
configuration input; only a successfully built immutable `AuthorityPolicy` is
executable. Migration policies and the other plan components likewise validate
at construction, before an operation future or database lease exists. The
plan also rejects an authority/migration combination when authority declares the
ledger's schema-qualified name as a sequence: PostgreSQL requires the ledger to
be a relation, and those object kinds share one schema namespace. The
compiled role's internal authority policy is deliberately not exposed, so its
ownership safeguard cannot be discarded accidentally.

This is additive inspection machinery, not a replacement for application
policy. Profile-specific objects, migrations, privileges, provisioning, routine
semantics, and durable-history protocols remain application-owned.
Declaring a relation can explicitly allow its owning composite row type's
default PUBLIC `USAGE` with `RelationPolicy::allow_row_type_public_usage`; the
field is deliberately visible so an unexpected row-type ACL is not hidden.
Direct role grants on that row type and standalone user-defined types require
an explicit `TypePolicy`.
Migration ledgers with row-level security enabled are rejected because a
filtered `SELECT` cannot prove complete migration history. Declared custom
dot-qualified parameters that are absent from `pg_settings` are conservatively
treated as SETtable by reachable execution identities; explicit cluster-wide
parameter ACLs remain independently inspected. `ParameterName` preserves the
complete custom name instead of applying the 63-byte catalog-identifier limit,
normalizes ASCII comparison keys across both parameter catalogs. Requested hidden
parameter metadata produces `ParameterUnobservable` and `Incomplete`, preserving
known findings. Under captured full current visibility, a bounded boolean-only
existence probe distinguishes missing built-ins from existing settings omitted by
pg_settings; it never transfers values or invents their missing context.
An unknown custom placeholder supplies conservative potential authority only.
Requiring its privilege produces Incomplete until its definition is observable;
syntax alone cannot distinguish an assignable placeholder, a reserved prefix or
a hidden extension parameter. The verifier never executes SET to test a value.
Reachable ADMIN authority includes both ordinary grant reachability and the
PostgreSQL 18 path where an active CREATEROLE identity can manage a non-superuser
target via ADMIN across membership edges that grant neither SET nor INHERIT.
Each usable target requires its own `RolePolicy::allowed_admin_roles` entry.
Even an allowed ordinary target is audited as authority the login can grant back
to itself with SET and INHERIT. PostgreSQL reserves grants and revocations of
membership in superuser roles to an already active superuser, so an ADMIN-only
edge to such a target does not create usable superuser authority.
Routine policies use `RoutineSignature::new` with canonical `RoutineType`
components from `pg_type`; aliases do not resolve to their underlying catalog
identity, and named argument declarations or arbitrary SQL type expressions are
not accepted. PostgreSQL stores every source-level array dimensionality under
one true-array type OID, so `RoutineType::array` intentionally renders one
`[]`. Array identity requires both the catalog array subscript handler and the
element type's reverse `typarray` link, keeping subscriptable vector types
distinct.

Run `cargo test -p batter-sqlx --features test-support --locked` for offline
contracts. Live cases are ignored in ordinary all-feature checks. Configure
`DATABASE_URL` for an external disposable database that only the live suite
uses, `BATTER_SQLX_AUTH_ACCEPT_URL` for a known-good password-authenticated endpoint,
and `BATTER_SQLX_ADMIN_URL` for a PostgreSQL superuser connection on a dedicated
disposable cluster, then run `bash scripts/test_sqlx_live.sh`; missing
prerequisites fail. Restricted-login fixtures use the admin endpoint for both
provisioning and login; it must admit their password-authenticated connections.
It need not share a cluster or database name with `DATABASE_URL`.
The separate `profile_privileges_live` target temporarily revokes PUBLIC
execution of `set_config` in that admin database. Restoration is acknowledged
separately before fixture drops, so a failed drop cannot roll back that grant.
Both restoration and fixture-cleanup errors are retained.
Do not run other live targets against that database concurrently; the runner
executes targets serially. Roles and parameter ACLs are cluster-wide. Custom parameter
names are unique per fixture. Process death or a failed restoration can still
leave the built-in function grant revoked, alongside test-owned cluster residue;
restore the grant externally or recreate the disposable fixture before reuse. The
authentication case first completes a query with those parsed connection options,
then changes only their password and requires exact PostgreSQL SQLSTATE `28P01`.
A trust endpoint, missing role or connection refusal is not equivalent.
The runner verifies
the exact atomic case inventory in `scripts/sqlx_live.py`, alongside the eleven PostgreSQL lease/read-only
verification cases, fourteen pool ownership cases and thirty-six authority-
and-protected-verification cases,
executes each target serially, and bounds every child process.
Cases can use up to six simultaneous server sessions, including retired sessions
and session advisory locks. Provisioning stays external.

## Managed routines and triggers

Every manifest declares a positive `ManagedRevision` (at most `i64::MAX`).
The application assigns its ordering; it is independent of SQLx migration
versions and of the content digest. Apply rejects a lower revision and rejects
the same revision with different content before managed DDL or application SQL.
The same revision/content can repair drift; a higher revision can install new
content or explicitly restore older source. Verification requires the expected
revision as well as the expected content.

Existing five-column ledgers require a baseline rollout: first deploy this
library with the **currently recorded manifest**, unchanged, and its declared
revision. Successful apply adds the release column in the same transaction;
pre-fence library versions then reject that ledger's shape. A mismatching
baseline returns `ManagedReleaseError::LegacyBaselineRequired` and changes no
managed objects. Deploy changed content only after baseline adoption. Do not
remove the release column to roll back; ship the desired source at a higher
revision. SQLx migrations run before this gate and may already have committed
when apply is refused. Direct administrative SQL and arbitrary application
migration code are outside the managed release fence.

A routine body kept as a copy inside append-only migrations hides every change
in a restated whole definition, and two branches that restate one routine race
silently. `batter_sqlx::managed` keeps routines and the triggers and
constraint triggers that bind them as source the application edits in place,
applies them after the versioned migrations and verifies them at readiness.
Migrations keep tables, columns, constraints, policies and data changes. See
[ADR-013](../../docs/adr/013-managed-database-objects.md).

```rust,no_run
use batter_core::operation::OperationContext;
use batter_sqlx::{PgLease, managed::{ManagedObject, ManagedObjectManifest, ManagedRevision, PublicExecute}};
use batter_sqlx::verification::{
    Identifier, QualifiedName, RoutineSignature, SqlxMigrationManifest, VerificationPlan,
    VerificationStatus, verify,
};
# async fn run(pool: &sqlx::PgPool, setup: &OperationContext, ready: &OperationContext,
#     migrator: &sqlx::migrate::Migrator, migrations: &SqlxMigrationManifest)
#     -> Result<(), Box<dyn std::error::Error>> {
let objects = ManagedObjectManifest::new(
    ManagedRevision::new(1).expect("positive release revision"),
    QualifiedName::new("app", "managed_objects")?,
    PublicExecute::Revoke,
    [
        ManagedObject::function(
            RoutineSignature::new("app", "touch_updated_at", [])?,
            "CREATE OR REPLACE FUNCTION app.touch_updated_at() RETURNS trigger
             LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at := now(); RETURN NEW; END $$;",
        )?,
        ManagedObject::trigger(
            QualifiedName::new("app", "records")?,
            Identifier::new("records_touch")?,
            "CREATE OR REPLACE TRIGGER records_touch BEFORE UPDATE ON app.records
             FOR EACH ROW EXECUTE FUNCTION app.touch_updated_at();",
        )?,
    ],
    [],
)?;

// Setup: migrations, then objects, on one lease and one session lock.
let lease = PgLease::acquire(pool, setup).await?;
let applied = setup.run("schema.apply", |_| lease.migrate_and_apply(migrator, &objects)).await?;
println!("managed objects {}", applied.digest());

// Readiness: the same manifest value, read-only, under the serving role.
let plan = VerificationPlan::sqlx_migrations(migrations).with_managed_objects(&objects)?;
let report = verify(pool, ready, plan).await?;
if report.status() != VerificationStatus::WithinDeclaredPolicy {
    return Err("database schema is not this release's".into());
}
# Ok(()) }
```

For application ownership and dependency grants that must publish with the new
bodies, use `PgLease::migrate_and_apply_with(migrator, &objects, async |sql| ... )`.
The callback receives only `&mut PgScopedSql` after the whole set exists and
before the same transaction commits. Return `Result<(), E>`; retain grant
policy and role safety checks in the application. The existing
`migrate_and_apply` remains the compatible no-application-work path, not a way
to make a later grant transaction atomic.

The callback runs under a native savepoint and assigned transaction identity.
On refusal, recovery of that savepoint and the same XID must succeed before
`ManagedApplyWithError::Application(E)` is returned. Failure to recover or
validate is `Unconfirmed { error, application }`, retaining any refusal.
An explicit callback `COMMIT` can already have published effects; detection
cannot undo it. This is not a SQL sandbox against deliberate transaction or
administrative manipulation. No error authorizes automatic replay.

After successful callback work, pending deferred constraints/triggers run via
`SET CONSTRAINTS ALL IMMEDIATE`, then the adapter rechecks managed identities,
definitions, ledger identity/shape/content/timestamps and PUBLIC execution.
Changes fail instead of becoming a misleading successful manifest receipt.
Owner and non-PUBLIC ACL changes are allowed. A final continuity check precedes
COMMIT. Native apply failures retain `ManagedApplyError` through `Apply`,
including `CommitUnconfirmed`; migrations already committed remain committed.
The callback form retires its session even on success and has no await after
acknowledged COMMIT. Cancellation still cannot prove remote rollback or resolve
an in-flight commit. See the method's rustdoc for an executable grant example.

The manifest is pure and bounded: at most 10,000 entries plus retirements, 1 MiB
per source and 64 MiB in total. Each `ManagedObject` is exactly one
`CREATE OR REPLACE FUNCTION`, `PROCEDURE` or `TRIGGER` statement, or one
`CREATE CONSTRAINT TRIGGER` statement (`ManagedObject::constraint_trigger`;
PostgreSQL has no `OR REPLACE` form for it, so that header is rejected), whose
header names its declared identity schema-qualified; the lexer recognizes
comments, quotes, dollar quotes and `psql`'s `BEGIN ATOMIC` rule. Routine
identities are structural `RoutineSignature`s; a trigger identity, plain or
constraint, renders as `"name" ON "schema"."table"`, and the two trigger kinds
share it as PostgreSQL shares their names, so declaring both is a duplicate.
`Retirement` explicitly drops a routine, trigger or constraint trigger; it
cannot overlap an entry. The ledger `kind` names are `function`, `procedure`,
`trigger` and `constraint_trigger`. `PublicExecute` has no default:
`Revoke` removes PostgreSQL's default `PUBLIC` `EXECUTE` from every managed
routine and verification checks it, while `Unmanaged` leaves it to the
application. The ledger is an application-named relation, never
`_sqlx_migrations`. `digest()` is a SHA-256 set digest over the policy, entries
and retirements, suitable for release evidence.

`PgLease::migrate_and_apply` and its `migrate_and_apply_with` form are the only
apply path. A session advisory lock
keyed by the ledger spans the migrator and one apply transaction, which:
creates the ledger when absent and locks it `ACCESS EXCLUSIVE`, refusing any
relation that is not exactly `identity text PRIMARY KEY`, `kind text`,
`source_checksum bytea`, `rendered_checksum bytea` and
`applied_at timestamptz` and `release_revision bigint`, all `NOT NULL`, without row security or inheritance;
drops retired triggers of both kinds, then retired routines, that still exist
as the retired kind (never `CASCADE`); executes each entry that is new, changed
or drifted, routines before triggers of both kinds, under
`check_function_bodies = on` and the session's own settings, and requires each
statement to have written exactly its declared identity and kind; revokes `PUBLIC` `EXECUTE` under `Revoke` and fails with
`PublicExecuteRetained` if a grant from another grantor survives; and rewrites
the ledger with each executed entry's
source checksum, rendered-definition hash and `applied_at`, plus a `manifest`
row holding the set digest. Entries whose ledger row and live rendered
definition are unchanged are not re-executed, so a steady-state startup takes no
trigger-table lock; `CREATE OR REPLACE TRIGGER` otherwise holds
`SHARE ROW EXCLUSIVE` on its table until commit. PostgreSQL cannot replace a
constraint trigger in place, so a pending constraint trigger is dropped (when a
trigger holds its name) and re-created from its source in the same
transaction, after the routines it binds. The drop holds `ACCESS EXCLUSIVE` on
the table until that commit, so no other session can read or write the table,
or fire the trigger, between the drop and the commit that installs it with its
routine body; unlike `CREATE OR REPLACE TRIGGER`, this blocks plain reads too,
and a drop waiting behind a long transaction stalls new readers and writers of
that table until it is granted. Batter sets no `lock_timeout`. A
pending plain trigger whose name a constraint trigger holds is dropped first
too, so a kind change converges in either direction without a retirement.
`DROP TRIGGER` removes either kind by name, so every trigger drop, a
retirement or a drop before a create, is decided under the table's lock: apply
takes `LOCK TABLE ONLY ... IN ACCESS EXCLUSIVE MODE`, the lock the drop needs
anyway, reads that trigger again and acts on the kind it finds. A retirement
drops only a trigger of its kind, so kind-exact retirement holds under the
lock even when another session replaced the trigger after apply first read the
catalog. The apply transaction is pinned to READ COMMITTED, because a
REPEATABLE READ default would make that read return the transaction's first
snapshot. Views and foreign tables cannot hold constraint triggers, so their
triggers are read again without `LOCK TABLE`, which would also lock a view's
base relations and refuses foreign tables. Every drop must then reach the
relation apply read: if another session replaced the view or foreign table by
a same-named table, apply fails with `IdentityMismatch` and rolls the drop
back. Before any retirement or drop, apply takes every lock its trigger
statements need on application tables:
- `ACCESS EXCLUSIVE` for retirements and drops;
- `SHARE ROW EXCLUSIVE` for other pending triggers;
- on each trigger's table and, for a partitioned table, on every partition of
  its tree, which a row trigger's statements lock as well.

It locks each relation on its own with `LOCK TABLE ONLY ... NOWAIT` in a
savepoint, partitioned tables before their partitions. When one is refused, it
rolls the whole round back and waits for that relation alone before trying
again. It waits for one relation at a time while holding none of the others,
so no lock order of other transactions, such as a routed write or a partition
read before a write through its partitioned table, can deadlock with it. Once
apply holds the whole set, it reads the partition trees again. If another
session attached, created, detached or dropped a partition before apply locked
its partitioned table, apply releases the set and takes the new one, so no
trigger statement locks a partition outside the set. A session `lock_timeout`
bounds each wait. After 32 rounds apply gives up, with the last refusal
(`55P03`), or with `Capacity` when the trees still changed in the last round.
After a trigger retirement apply reads the catalog again, because retiring a
partitioned table's trigger also drops its partition clones. If another
session replaced a managed trigger meanwhile, that read can add work on a table
outside the set, or a drop where the set holds only `SHARE ROW EXCLUSIVE`.
Apply then fails with `IdentityMismatch` for that trigger before requesting
another lock, and the retirements roll back with the rest. Run it again once
the concurrent change has settled.
All drops still run before any routine source or trigger create. Locks that
routine validation takes, and triggers on views and foreign tables, are not
part of the set. Nor are foreign partitions, which `LOCK TABLE ONLY` refuses: a
plain row trigger statement on their partitioned table locks them while holding
the rest of the set, so a transaction holding a foreign partition can still
deadlock with that apply. A constraint trigger cannot exist on a partition tree
with a foreign partition.

The lock step needs privileges that the trigger statements alone do not:
- `CREATE [OR REPLACE] TRIGGER` needs `TRIGGER` on the table, and on every
  partition for a row trigger on a partitioned table;
- `DROP TRIGGER` needs ownership of the named table only;
- each `LOCK TABLE` needs `MAINTAIN`, `UPDATE`, `DELETE` or `TRUNCATE` on its
  relation, partitions included.

An applying login that owns every trigger table and partition already holds
these. Otherwise apply fails with `ManagedApplyError::Statement`
(SQLSTATE `42501`) before changing anything. That happens, for example, when
the login holds only `TRIGGER` on a table, or when another role owns a
partition. Batter grants nothing. The owner of each relation grants
`MAINTAIN`, which allows no data changes, in its own provisioning or
migrations. Grant it on each table and on each partition, including
partitions added later:

```sql
GRANT MAINTAIN ON TABLE app.events, app.events_east, app.events_west TO app_migrator;
```

Declare a constraint trigger in the manifest rather than in a migration: a
migration commits before apply and could bind only the previously installed
body, or no body at all on a fresh database. Every error, cancellation or
deadline retires the connection. Any uncommitted transaction ends when the
server session ends. Among returned `ManagedApplyError` variants, only
`CommitUnconfirmed` leaves installation uncertain. Interruption while `COMMIT`
is in flight also leaves its outcome unknown, and interruption during the
subsequent unlock or pool-return cleanup can discard an already committed
result. Neither interruption nor retirement proves rollback or authorizes
replay. Read-only verification inspects the current installed state; it does not
acknowledge termination of a retired session still completing work.

`VerificationPlan::managed_objects`, `with_managed_objects` and
`verify_managed_objects` take `ACCESS SHARE` on the ledger before the snapshot,
then report `MissingManagedObjectLedger`, `ManagedObjectLedgerShape`,
`LedgerRowSecurity`, `ManagedObjectSetDigest`, `MissingManagedObject`,
`UnexpectedManagedObject`, `ManagedObjectChecksumMismatch`,
`ManagedObjectDrift` (live definition absent, of another kind, or rendering to
another hash), `RetiredManagedObjectPresent` and, under `Revoke`,
`ManagedObjectPublicExecute`. A concurrently replaced or inherited ledger is
`UnprotectedManagedObjectLedger` and Incomplete. Both phases render
`pg_get_functiondef` and `pg_get_triggerdef` under fixed `search_path`,
date/time, float, money and quoting settings, because that text qualifies names
relative to the session search path; a trigger's hash also covers whether it is
enabled, so disabling a managed trigger out of band is drift that apply repairs
by re-enabling it. A constraint trigger's rendering includes its `FROM` table,
deferrability and `WHEN` clause, so re-creating it out of band as
`NOT DEFERRABLE` is drift too. The serving role needs `USAGE` on the
ledger schema and `SELECT` on the ledger, nothing else.

Limits stay explicit. Batter does not choose source, transfer ownership (newly
created routines belong to the applying login; run the application's owner
policy after apply), grant anything beyond the `PUBLIC` policy, or touch the
SQLx ledger. An entry removed without a retirement stays in the database
unmanaged. Changing a routine's return type, `OUT` parameters or input parameter
names, or removing a default, needs a migration that drops it first. An object
that still depends on a retired routine (a trigger, or a `BEGIN ATOMIC` body
being edited to stop using it) blocks that retirement in the same apply. A
constraint trigger's name must also differ from every other constraint on its
table, because PostgreSQL records it in `pg_constraint`; for the same reason a
constraint trigger renamed out of band keeps its old constraint name, and
re-creating the declared trigger then fails (`23505`) until the renamed one is
retired under its new name in the same manifest or dropped. A retirement drops
only its own kind: `Retirement::trigger` no longer drops a constraint trigger of
its identity, which earlier releases reported as a plain trigger; use
`Retirement::constraint_trigger`. On a partitioned table, PostgreSQL clones a
declared trigger onto every partition. Only the declared table's own definition
and enabled state are hashed, so a clone disabled on one partition is not
drift. The drop's lock covers every partition until commit. A clone cannot be
declared or retired on a partition; declare and retire it on the partitioned
table. Installation enforces the manifest release revision under the ledger
lock. A PostgreSQL upgrade that changes deparsed text reports drift until the
next apply. Lexical validation does not
prove a body correct. The runnable consumer is
[`examples/postgres-lifecycle`](../../examples/postgres-lifecycle/src/schema.rs).

## Optional fixture support

The `test-support` feature exposes `test_support::FixtureSuite`, declared native
pool capacity, ordered template inputs and bounded lock observation. Use
`FixtureSuite::start` to retain native acquisition producers before cancelling
waiters is possible. The driver joins producers after body exit, then closes
pools, cleans leases and drains deferred cleanup. Reports preserve acquisition
failures even when the body handles them. Template initializers must be Send and
static; panic reaches upstream's awaited abort path. Their own pools/operations
still require explicit close/join.

Harness clones share native admission; other owners must release leases for
waiting acquisitions to progress. The caller owns server shutdown after all runs
finish. Owned reports and borrowed wait views are must-use; driver join alone
is not fixture success. Internally, each run owns either the live driver or its
retained result; repeated observations borrow that same completed report or task
error, and consuming extraction moves it out. `FixtureRun::wait` can be cancelled and resumed; dropping it loses report
observation, and runtime death has no completion guarantee. `PoolAcquire` means
cleanup is pending; low-level `Connect` reports attempted cleanup. The low-level
fixture owner is must-use and still requires explicit finish. Provisioning and
caching stay upstream; migrations and row builders stay consumer-owned.

Owned runs can opt into `with_session_observer(SessionObserver)` before acquisition.
After tracked pool close, an independently budgeted admin pool must observe no
sessions for that database. Timeout/error retains the lease and parks its cleanup
until `SessionObserver::retry_with`; independent databases continue. Every failed
attempt survives recovery in `DatabaseCleanup::observation_failures`. Stop new
connection producers before observation; absence does not prevent future sessions.
`wait_for` returns pending without cancelling work; `cleanup_progress` reports
historical phases and errors. Pending is not clean reuse. Dropping the retry
control can strand a parked driver; runtime loss can trigger destructive native
lease Drop. The low-level manual APIs do not use this optional observer.

Pool configuration and connectivity errors share their SQLx-typed cause through
`Arc<sqlx::Error>` in `FixtureError::PoolAcquire` and
`DatabaseCleanup::pool_failures`; handling an error in the body cannot make the
report successful. Opening stops at the first failure, and the cause does not
name the failing declaration. Inspect all report branches after finish,
including separate consuming-cleanup and deferred-drain causes.

### Fixture pools for separately provisioned logins

`ConnectionPlan::new` declares pools that authenticate with the lease URL's own
login, the harness admin that owns the disposable database.
`ConnectionPlan::declare(reserved)` returns a `PlanDeclaration` whose `pool`
method takes a `PlannedPool` and returns an opaque `PoolKey`; `finish` applies
the same capacity rules. `PlannedPool::password_login(options, username,
password)` declares a real restricted PostgreSQL login, with the password typed
as `SecretString` so it cannot be swapped with the username. Only the username and
password change: server address, socket, database, TLS settings, startup options
and statement cache come from the acquired lease, so no declaration can select
another server or database. The lease owner's password (URL, `PGPASSWORD` or
passfile) is always replaced. Each lease parses its URL once and refuses a URL
whose database is not the lease's own, as a `dbname` query parameter would
cause, with `LeaseDatabaseMismatch` inside `sqlx::Error::Configuration` before
any pool exists. The `fixture_lease_database_mismatch_retained` live probe proves
that refusal and its retention on both the owned and low-level paths. Select pools with `FixtureDatabase::pool(key)` (or
`DatabaseFixture::pool(key)`); a key from another plan selects nothing.
`pools()` keeps declaration order for inspecting every pool, such as close
checks; on a `declare` plan an index does not record which login a pool uses.

For every lease, all declared pools are constructed and registered, in order and
with no intervening await, before the first connectivity check runs any
`after_connect`. After a failed check,
every declared pool is closed before lease cleanup: by the owned driver
(`PoolAcquire`) or before the low-level `Connect` returns. Cancelling an owned
`FixtureScope` acquisition waiter also leaves every pool registered; cancelling
low-level `empty`/`from_template` drops the half-built fixture unclosed and can
invoke destructive lease Drop, as before. Pools without eager
`min_connections` open nothing until used. An eager pool (`min_connections > 0`
with both lifetimes disabled) starts SQLx's background connection, including
its `after_connect`, while it is constructed, possibly before later pools are
registered; its close can wait for a failing `after_connect` up to SQLx's
internal deadline. Session policy belongs in
native hooks such as `PgSessionProfile::reset_and_apply` in `after_connect` and
`after_release`; `PgProfiledPool` and `RunledgerDatabase` constructors cannot host
fixture pools. When the server's `pg_hba.conf` rule for the lease's transport
uses password authentication, a wrong password fails the check immediately with
native SQLSTATE `28P01`; a `trust` rule accepts any password (`system_user` is
NULL), so credential tests should assert `system_user`. A failing `after_connect`
or a role connection limit ends as `PoolTimedOut`.

The consumer or outer server owns role provisioning (LOGIN, fresh password,
bounded VALID UNTIL), grants and `DROP ROLE` after inspecting the report. Grant
per-test privileges inside the lease, for example through the lease-login pool;
grants to a per-run role inside a retained template would outlive the run and
block `DROP ROLE`. Lease cleanup forcibly drops the database, which terminates a
lingering restricted session only when the harness admin may signal it
(superuser, member of the role, or `pg_signal_backend`); otherwise the report
shows the cleanup failure. The binding to the lease holds when each pool is
constructed: native `PgPool::set_connect_options` can retarget later connections
and `PgPool::connect_options` reveals credentials. Never Debug-format native
connect options. Client-certificate logins and detached-session quiescence
beyond `SessionObserver` are not claimed.

Session retries broadcast to all users of that control. Unread requests coalesce;
a request during an active attempt is consumed after failure without cancelling
that attempt. The full attempt budget includes pool acquisition; timeout means
no absence witness, not proof of surviving sessions.

Parked leases retain the upstream harness's admission permits. Exhausting a
shared harness with unresolved observations can block other runs' acquisitions
indefinitely. Recover the parked leases before awaiting more capacity; keeping
databases retained does not guarantee progress for another run.

Retry replacement never closes the previous pool. An observer mistakenly inside a
disposable database must be explicitly closed before a corrected retry. Same-server
identity and normal native catalog visibility remain caller preconditions; database
name presence is not a cluster identity check. Redacted report summaries separate
failed consuming database cleanup from retained pool and observation failures.


### Native migration execution

`PgLease::migrate(&Migrator)` consumes the lease while retaining its physical
connection internally. The application selects and configures its native SQLx
bundle; SQLx owns migration locking, history and checksum validation. A failed or
interrupted migration retires the connection, including a native validation error
that leaves its advisory lock held. Success uses the ordinary idle-state proof
before reuse. Await the method inside the enclosing operation budget.

The redacted `SqlxFailure` retains the original `MigrateError` inside
`sqlx::Error::Migrate`; trusted diagnostics may inspect it. There is no raw
connection callback, second migrator implementation or automatic migration on
pool construction. No local result proves server-session termination.
`PgLease::migrate_and_apply` runs the same migrator and then applies
[managed routines and triggers](#managed-routines-and-triggers) on the same
connection.

### Foundation dependency direction

No SQLx feature depends on Runledger. `run_atomic`, `PgScopedSql` and
`PgReadOnlySnapshot` are generic building blocks for persistence libraries.
Domain adapters depend on this package; it never imports their domain types.
