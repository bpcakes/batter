# Native Runlimit packages

## Purpose
Five native packages in the root Batter workspace own policy validation, key derivation,
quota/attempt storage and transport adapters. Follow the root guide and Beads tracker.
Keep coordinated version 0.4.0, native licenses, strict lints, and publication
restricted to crates.io. These packages
cannot depend on Batter or introduce its facade into native consumption.

## Key entrypoints
`runlimit-core` owns validated policies/decisions and opaque subject derivation;
`runlimit-memory` owns bounded process-local stores; `runlimit-postgres` owns
transactions, migration families and bounded cleanup; `runlimit-http` owns response
metadata; `runlimit-axum` owns the explicitly caller-controlled native layer.

`batter-runlimit` reexports all five as `batter::runlimit::native`, `::memory`,
`::postgres` and `::native_transport::{http, axum}`, each behind its own feature.
That is reachability for consumers, not a dependency on the facade and not a
transfer of ownership. Renaming or removing a public native item changes the
facade's surface, so treat these packages' public APIs as consumer-facing. The
transport packages are reached through `native_transport` precisely because they
are caller-controlled and are not the adapter's protected assembly.

## Edit here for X
Native algorithms and persistence belong here. Operational factory execution and
protected authenticated assembly belong in `crates/batter-runlimit`. Applications
own credentials, identity normalization, proxy trust, response bodies and policies.
Never rewrite published migrations or persistent lock/key derivation protocols.
The import inventory retains original SQL/license digests; new schema work adds
forward migrations instead. A superseded statement gets a new file beside its
executor; the unexecuted original moves to `provenance/`, outside every package. Source-copy consumer work is tracked by batter-isdr.2.

## Invariants

- The memory fixed-window and PostgreSQL backends implement the same anchored
  fixed-window semantics. `GcraStore` implements only `GcraPolicy`. Both
  public in-memory stores are thin wrappers over one private shell,
  `runlimit-memory/src/shell.rs`, which owns their clock, shards and
  observer, construction, `Debug` output and error shaping; do not give
  either store its own copy. Their shared `MemoryBatchError`,
  `PoisonedShardError` and `MemoryStoreStats` live in `src/errors.rs` and
  `src/stats.rs`, not in either algorithm's module. The shell drives one
  private consuming shard/batch session
  (`runlimit-memory/src/shards/session.rs` and its `batch` module). The session
  retains the check or validated batch and its routing from lock acquisition
  through preflight. The shard owner retains the configuration used at
  construction for batch validation, cleanup budgets, statistics, and poison
  recovery. All fallible quota arithmetic precedes recording the
  monotonic clock and pruning. Batch cleanup uses the full per-shard check
  count. Fixed-window batches then evaluate quota and capacity in input order
  through the first denial. On success the same guards, timestamp, checks and
  routing pass to commit. Fixed-window batches build the output allowances as
  they charge each unique key. GCRA retains its evaluated updates through
  cleanup and capacity preflight. Only a preflighted single or batch session
  can commit. Observers run after shard locks drop.
- The memory and PostgreSQL attempt backends evaluate one lease lifecycle,
  `runlimit_core::attempts::AttemptState`. Lease expiry counted as a failure,
  the quiet-period reset, the busy and backoff denials and the failure delay
  are derived only by its `settle`, `admit` and `complete` and by
  `AttemptPolicy::delay`. A backend decodes storage into that enum and persists
  the lease it grants and the completion it applies; it keeps no loose lease,
  failure or retry fields and no second copy of a rule. Only a transition
  builds a `DeniedAdmission` or an `AppliedCompletion`, each pairing the
  narrower state it can leave with the denial or completion that state gives;
  keep their fields private rather than widening either to `AttemptState`. A
  lease is granted for the whole policy lease or refused: where its deadline
  is not representable `admit` returns `DeadlineOverflow`, which memory
  reports as `ClockExhausted` and PostgreSQL as its storage-range invariant.
  Do not saturate a lease deadline. Every admission result carries the
  subject's state at the evaluation instant, a grant and a refused deadline
  included, so a memory admission that fails after evaluating still stores
  it. A lease token is the
  only completion fence, so a backend never issues one again for a subject
  while an older receipt can still present it, across removal and recreation
  of the stored subject included: memory numbers leases from one store-wide
  counter and PostgreSQL generates a random token. Tokens are unique per
  subject only, so a completion takes its store, policy and subject from the
  receipt. Memory clamps its clock
  and stores the settled state on every evaluation, cleanup scans included.
  PostgreSQL samples the server clock and leaves the subject's row unchanged
  on a `Busy` or `Backoff` denial and on a stale completion, so a backwards
  clock step re-evaluates the stored row at the earlier instant
  (`batter-ctk7.22`); do not store that settlement on one path only. A
  `StorageCapacity` denial is not read-only: it commits the bounded cleanup of
  expired rows. PostgreSQL completion must lock, sample
  the clock and check its fence in one statement, so that statement applies
  the live-lease case in SQL and reads its delay from the bound
  `AttemptPolicy::delay_schedule`; never restate the formula in SQL.
  `runlimit-postgres/tests/attempt_state.rs` holds both backends to one
  scripted lifecycle, and a new attempt rule extends that script.
- A policy configuration fingerprint is part of every storage key. Changing
  any storage-relevant configuration never reinterprets an existing counter.
- Numbers are validated once, where they enter. `Capacity` is nonzero and at
  most `MAX_LIMIT`; `QuotaPeriod` is nonzero, whole milliseconds, and at most
  `MAX_WINDOW`. `RateLimitPolicy` and the built-in policy accessors return
  these types, `QuotaDenial::new` takes a `Capacity` and cannot fail, and
  nothing downstream re-validates a quota, capacity, or period. The only
  relation checked at decision construction is `available <= capacity`.
- Enforced and shadow-denied checks do not consume quota. Storage-capacity
  denials are always enforced, and the decision types enforce this: only a
  validated `QuotaDenial` can be shadowed, and the Serde `shadow_denied` wire
  object only parses a `quota_exceeded` reason.
- Decision metadata is validated where it is constructed, never where it is
  serialized. Every constructible `Decision`, `Denial`, and `BatchDecision`
  is reportable and serializable; serialization must not reject their metadata,
  and new invariants belong in their constructors. Constructors that check an
  invariant return `Result`; there is no panicking sibling with a shorter
  name. A batch denial carries its batch size and its index is validated
  below that size, and an allowed batch carries at least one allowance, so a
  batch decision never names an input it did not contain.
- An empty batch is a `BatchError::EmptyBatch` failure, never a vacuous
  allowance. A caller that filtered every check out must fail closed rather
  than admit the request without evaluating a policy.
- The public API is designed for AI-agent consumers. No public enum is
  `#[non_exhaustive]`, errors included: consumers match errors to choose
  fail-closed responses and retry behavior, so a new variant is a compile
  error in every consumer rather than a fallback arm, and adding one is a
  semver-signaled change. Every dispatch point is exhaustive: `DecisionView`,
  `BatchDecisionView`, `Denial`, `AdmittedView`, the observation enums
  `Observation`, `AdmissionOperation`, `AdmissionOutcome`, `ConsumptionStatus`,
  and `CleanupOutcome`, the adapter rejection `RateLimitRejection`, and the
  HTTP `QuotaState`. Do not add accessors that answer for several outcomes at
  once with an `Option`, and do not make a field optional that every producer
  fills in: `CapacityObservation` always names its shard because every bounded
  backend that reports capacity is sharded. Expose new metadata on the view
  variant it belongs to, and encode header rules such as rounding up in types
  like `Delay` rather than in documentation. `Delay` is the one type for every
  backend-measured duration that feeds a whole-second header field.
- An error enum contains only variants its operation can produce. Single
  checks and batches have separate error types, `Limiter::CheckError` and
  `Limiter::CheckAllError`, so a single check's error never carries a
  batch-only variant such as a duplicate key. A defensive variant for a state
  the code cannot reach is deleted, not documented.
- There is one way to reach each datum and one way to derive each value.
  `KeyHasher::hash_for` is the only quota-subject derivation and returns a
  `PolicySubject` that retains the exact policy reference;
  `KeyHasher::hash_attempt_for` is its attempt-policy counterpart, and both
  go through the one private `KeyHasher::derive` encoding. Attempt backends
  identify stored state by `AttemptSubject::counter_key`; PostgreSQL derives
  every family's capacity shard, which it locks, with
  `protocol::capacity_shard`, and decides whether that shard has room for a
  new row only with `protocol::shard_admits_new_row`, while memory
  serializes on one store lock. Golden
  vectors pin each persisted encoding; never add a derivation, fingerprint
  or shard routine without one. `Check::new`
  accepts only that bound value, so the normal derivation-to-check path has no
  second policy argument. Operations that expose an unbound `SubjectKey` are
  explicit escape hatches and must say that the key can then be rebound; an
  already-opaque `SubjectKey` must be bound explicitly before it can become a
  check. An Axum extractor returns only an opaque `SubjectKey`, and the layer
  alone binds that key to the configured policy it evaluates and records.
  `Denial` is one enum, not an opaque value plus a view. Constructors are named
  `new`; every `with_*` method is a builder that takes `self`.
- `permits_request()` is the only boolean admission predicate on `Decision`
  and `BatchDecision`. Do not add sibling predicates such as `would_deny()`:
  a predicate that is true for shadow denials compiles cleanly as a rejection
  guard and silently turns shadow mode into enforcement. The same rule covers
  fallible conversions: `BatchDecision` has no `try_into_allowed()`, whose
  `is_ok()` was an `is_allowed()` predicate that is false for a shadow denial,
  and no `try_into_single_decision()`, because every backend shapes a single
  decision directly. `Decision::admit()` is the typed split into `Admitted` or
  `Denial`; everything else goes through `view()`. Types that can only hold a
  subset of outcomes use the narrower type: an allowed batch view is
  `&[Allowance]`, an adapter rejection carries `Denial`, an admitted request
  carries `Admitted`, the `-11` HTTP service-limit encoder accepts only
  `draft_11::QuotaState` and the `-12` one only an `Allowance`, so a
  storage-capacity denial cannot reach either.
- Each `draft-ietf-httpapi-ratelimit-headers` revision is its own
  `runlimit-http` module (`draft_12`, `draft_11`) that spells only its field
  names and parameter keys. Policy-name validation, the Structured Field integer
  range, `HeaderField` and `EncodingError` exist once, at the crate root, so
  every revision rejects a field they share with the same error. A revision encodes only
  what a decision states exactly: `draft_12` sends an allowance's available
  quota, never a window no decision states or a remainder a denial does not. A
  superseded revision is a wire format clients parse: its module keeps emitting
  byte-identical fields, pinned by golden tests, until its announced removal.
- HTTP adapters must record every stacked layer's admitted decision. A request
  that passes several `RateLimitLayer`s carries one `Admissions` extension
  with an `Admission` per layer in evaluation order; a layer must never
  overwrite another layer's entry.
- Multi-check operations are all-or-nothing and preserve the caller's input
  order in returned decisions. A batch rejects mixed quota modes because a
  shadow denial consumes nothing: a shadow policy exhausted inside an
  otherwise enforced batch would either consume the enforced members or stop
  them counting. Shadow one policy of a multi-policy batch by checking it
  separately; document this trap wherever shadow mode is introduced.
- `Limiter::check` and `Limiter::check_all` futures do no work before their
  first poll. The type system cannot express this, so every backend keeps a
  regression test that drops an unpolled future and proves nothing was
  evaluated or consumed. A synchronous backend keeps `async fn` bodies and
  suppresses `clippy::unused_async_trait_impl` per method with that reason;
  never take the lint's `future::ready` suggestion, which evaluates eagerly.
  Test doubles follow the same rule.
- Retry and replenishment delays are measured from the backend's authoritative
  evaluation time and round up when converted to whole-second headers.
  Both PostgreSQL limiters (fixed-window and GCRA) subtract database-clock
  elapsed time from the evaluation sample through the path's last statement,
  saturating at zero. GCRA's shard watermark clamps evaluation and persisted
  state only, never the elapsed-time sample. Commit and transport latency may
  still conservatively overstate the delay at the caller.
- PostgreSQL builds every decision from the database response before the
  transaction is finalized. A malformed response is a pre-commit
  `StorageInvariant` failure, never a decision that may already have consumed
  quota, and a single check is shaped directly rather than converted from a
  batch of one.
- The three PostgreSQL limiters share one private shell and do not carry
  their own copies of it. `runlimit-postgres/src/base.rs` owns the pool,
  runtime bounds, observer, `Debug` output, the one migration path and bounded
  connection acquisition, and the quota limiters' observed check, batch and
  cleanup wrappers: their timing, batch validation before a connection is
  acquired, the zero-row cleanup short-circuit and the one maintenance
  connection. `src/transaction.rs` owns the guarded connection and
  the one transaction type, which refreshes the server timeouts before every
  statement and before commit; quota checks and cleanup differ only in the
  `Family` that names their phases and classifies their failures. Both quota
  limiters shape and finalize a decision through `admission::finalize`, and
  `src/pending.rs` is the only place a delay loses authoritative elapsed
  time. Do not add a second connection, timeout, migration or elapsed-time
  path beside these. Live suites share `tests/support`'s `IsolatedSchema` and
  shard-key helpers. `src/statements/live.rs`, the one live unit test, needs
  the private statement inventory and cannot reach that module, so it
  provisions its own schemas and connects with the path a limiter pins.
- Every limiter transaction opens in `transaction::BoundedConnection::begin`.
  Its one statement, `OPEN_TRANSACTION_SQL` in `src/statements/session.rs`,
  sets the server timeouts, checks the limiter's `PostgresSchema` (it exists,
  the role holds `USAGE`, `PUBLIC` lacks `CREATE`) and pins the transaction's
  `search_path` to `"<schema>", pg_temp`, so a `BoundedTransaction` exists
  only once pinned. `PgLimiterBase::migrate` runs `PIN_SESSION_SQL` on its
  one connection and always closes it. Those two statements run under the
  caller's path, so they call only `pg_catalog`-qualified functions and use
  no operator (`IS NULL`, `COALESCE`, `CASE`, `AND` and `NOT` are syntax);
  keep both that way. Every other statement runs under the pinned path and
  still names catalog functions and non-keyword casts (`pg_catalog.text`,
  `pg_catalog.bytea`) by their `pg_catalog` names, and multiplies `extract`
  by `1000::numeric`, a second defence behind the pin that
  `src/statements/tests.rs` checks without a database. It does not protect
  an unpinned `attempts::low_level` caller, whose operators and table names
  still resolve through its own path: that caller owns the transaction and
  must pin the path itself, as Batter's profiled sessions do. A multi-array
  `unnest` is spelled
  `ROWS FROM (pg_catalog.unnest(a), ...)`, because PostgreSQL only rewrites
  the unqualified spelling.
- Every operational statement is a `Statement` in `src/statements/`, a
  closed enum generated from each family's `statements!` block, whose text is
  a string literal or `include_str!` of a `.sql` file directly in `src`; add a
  statement there, and a new family to `families!`. `Statement::query`, in
  `src/transaction/bound.rs`, returns a `Bound` whose query is private to the
  `transaction` module: it runs only through `BoundedTransaction` or, for
  `low_level`, the two `*_on_caller_pinned` functions. The crate's `clippy.toml` disallows
  sqlx's SQL-text entry points, query values, transactions opened with SQL
  text, advisory-lock helpers and migrator runs everywhere else, and
  `src/statements/probes.rs` calls a sample of those entries under
  expectations, so the build fails if that file stops being read. Integration tests may use
  raw SQL behind their crate-level allow. Each statement types its own
  parameters wherever its context leaves the type open
  (`($1::BIGINT[])[1]`, `$8::pg_catalog.timestamptz`), because
  `src/statements/live.rs` prepares every statement, unbound, in its
  family's freshly migrated schema.
- `tests/search_path.rs` is the evidence for the pin. A hostile schema ahead
  of `pg_catalog` holds raising overloads of every catalog function and
  aggregate the SQL calls, at the argument types it passes, and of the
  comparison, arithmetic and concatenation operators over the types it uses,
  plus look-alike tables and domains, and every session holds look-alike
  temporary tables. Every operation, `migrate` and the low-level seam's
  claim, finish and complete under a caller-pinned transaction included, must
  decide correctly and leave the session's own path unchanged; a missing
  schema, a role without `USAGE`, a schema `PUBLIC` may create in and a table
  missing from the schema while another schema on the session's path holds
  one must fail closed. Add a new statement's functions, argument types and
  operators to that hostile set, and its catalog functions and non-keyword
  types to `CATALOG_NAMES` in `src/statements/tests.rs`. Published migrations stay immutable and
  unqualified; `migrate` runs them under the pinned path.
- Threat model of the pin (`batter-39wm.4`, design assessment 9): a role that
  neither owns the limiter schema nor is a superuser, but can create objects
  in some schema on the pool's `search_path`, must not change which function,
  operator, type or table a limiter statement resolves. The limiter checks
  that its schema exists, grants `USAGE` and denies `PUBLIC` `CREATE`, and
  pins the path. It does not defend, and a review finding that needs one of
  these is closed by citing this list, not with code:
  - the owner's, a superuser's or a deployment grant's actions: DDL, row
    copies or triggers on the limiter schema and its tables, `CREATE` or
    `TRIGGER` granted to an individual role, and objects left from an earlier
    grant;
  - state the application leaves on its own pooled sessions: temporary
    objects, session settings and advisory locks;
  - SQL the application runs inside a transaction the limiter's statements
    share, `AttemptRunner`'s decision and every `attempts::low_level` caller
    included, and a low-level caller that does not pin the path or uses a
    connection to another store;
  - wiring mistakes, such as completing a receipt through a limiter for
    another schema or database.

  Stop rule: repair a finding only when it shows a concrete failure under
  these attacker privileges or a specific repository invariant the canonical
  API violates. If its fix would add a statement, a round trip, a public item,
  an error variant or a check in a coupled phase, or a repair causes a finding
  in the next phase, stop and reopen the design with the owner first.
- Raw subjects must not enter storage, logs, or error messages. Applications
  should derive subject keys with a secret of at least 32 bytes.
  `SubjectKey::from_digest` exists for tests and already-opaque digests only.
- PostgreSQL 0.1 storage is not hard-cardinality-bounded. Deploy it behind a
  bounded local gate, schedule expired-row cleanup, and monitor table growth.
- PostgreSQL 0.2 storage is hard-bounded per persistent capacity shard. Keep
  the shard derivation and database ceiling stable, schedule expired-row
  cleanup to reclaim slots, and monitor shard skew and table growth.


## Common commands

`python3 scripts/check_runlimit_consumer.py` runs native and facade consumers
from a Git-free source copy with the selected compiler and no consumer patches.
Run from the repository root:

```sh
bash scripts/verify.sh
python3 scripts/test_matrix.py runlimit
python3 scripts/check_runlimit_workspace.py
RUNLIMIT_POSTGRES_TEST_DATABASE_URL=postgresql://... cargo test -p runlimit-postgres --tests --all-features --locked -- --ignored --test-threads=1
```
Local verification and CI use the root pinned toolchain, which is also the
declared minimum. Use only disposable PostgreSQL fixtures for live tests. CI retains PostgreSQL 16;
record actual versions and executed platforms. No database is needed to compile.
See [import provenance](IMPORT.md); use the root tracker, not upstream administration.
