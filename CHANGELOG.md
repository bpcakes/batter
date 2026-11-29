# Changelog

## Backlog migration — 2026-09-08

Audited Markdown delivery requirements into dependency-linked Beads with completed
and deferred outcomes preserved. Removed duplicate roadmap/task lists; docs retain
contracts, capability facts and validation history.

## Unreleased

- Breaking: guarded flags writes now require the identity of an observed
  audit event. Replace `Precondition::UnchangedSince(version)` with
  `Precondition::UnchangedSince(listing.revision)` after reading the key.
  For an absent row, replace `UnchangedSince(Version::new(0))` with
  `UnchangedSince(RevisionGuard::Initial)`. Read the display counter with
  `listing.revision.version().get()` in place of `listing.revision.get()`.
  Add `Refusal::RevisionHistoryMismatch` to exhaustive refusal matches.
  Already-satisfied requests still return `Unchanged`.

- Breaking: for a positive revision, replace CLI argument
  `--if-revision "$revision"` (from `data.revision`) with
  `--if-revision "$guard"` (from `data.revision_guard` in `show` or `list`).
  The absent-row argument remains `--if-revision 0`. A bare positive counter
  exits 2 with `--if-revision requires 0 or VERSION/UUID from the revision_guard field of show`.
  A guard naming a missing event exits 3 with `data.refusal = "revision_history_mismatch"`.
  Before running `list` or `show` under an existing catalog-read login,
  apply the updated grant fragment. An old grant can return SQLSTATE
  `42501` until the login has `SELECT (version, publication_id) ON flags.flag_audit`.

- Breaking: a first last-good write can replace the inherited cache at a
  lower version while the destination is still the file observed at startup.
  Previously, opening on version 7 and later publishing version 2 could
  replace a concurrent writer's version 8. The same sequence now keeps 8.
  When the destination cannot be read, the pending write reports
  `LastGoodStatus::Waiting` with `PersistFailure::Io` and retries.

- Breaking: `WriteOutcome::Uncertain` carries the proposed audit identity.
  Replace `Uncertain { proposed_version, .. } => proposed_version` with
  `Uncertain { proposed_write_id, .. } => proposed_write_id.version()`.
  For reconciliation, compare the full `proposed_write_id` with the retained
  audit event. A deprecated counter field could disagree with that identity,
  so the Rust type omits it. CLI JSON derives its existing `proposed_version`
  from the new `proposed_write_id` field.

- Add `batter_flags_postgres::WriteInterrupt` and
  `PooledStore::submit_with_interrupt`. One interrupt can span a command's
  reads, write preparation and settlement: a request is retained once seen,
  and a dropped sender disables it for every later wait. `submit` keeps its
  one-shot receiver and wraps it. The `batter-flags` command uses it so a
  signal during COMMIT still stops the follow-up fleet read (`batter-jkw6.64`).

- Breaking: rollout confirmation uses the write ID returned by an acknowledged
  write. A restored history can omit or reuse a numeric version.
  Replace `fleet.rollout(version)` with
  `store.rollout(write_id, deadline).await?.1`, and
  `batter-flags fleet --version 8` with `batter-flags fleet --write 8/UUID`
  using the complete `data.write_id` from the write or history report.
  An exhaustive `match rollout { Reached { .. } => …, Pending { .. } => …, NoLiveProcess => … }`
  now includes `WriteAbsent => …`. A version-only compatibility shim could
  confirm a different write after a restore, so it is omitted.
  Replace `Written { version, .. } => version` with
  `Written { write_id, .. } => write_id.version()`, and
  `WrittenUndeclared { version, .. } => version` with
  `WrittenUndeclared { write_id, .. } => write_id.version()`.
  Replace `entry.version` with `entry.write_id.version()` for history rows.
  A duplicate public counter could disagree with the ID, so these field
  changes have no deprecated shim. Reapply the audited-write grants to allow
  the writer to read the identity of its trigger-created audit row.

- Flags schema revision 2 identifies each audit event across restores. Migrate
  and apply the updated serving and fleet-read grants before upgrading. The
  fleet reader keeps older version-only heartbeats pending. Registered flags
  operations use the pool’s effective role after reset, and unreadable rows
  are isolated during write-side invariant checks.

- **Breaking:** `batter::runlimit::http::HttpQuota::new` takes the
  `KeyHasher` as its third argument, and the subject selector receives a
  `SubjectDeriver` for the policy it checks instead of `&L::Policy` and
  returns the `DerivedSubject` that `deriver.derive(material)` makes instead
  of a `SubjectKey` (`batter-39wm.8`). Only the boundary creates a deriver,
  with its hasher and that policy, so a protected route can no longer check
  an unbound key, an opaque `SubjectKey::from_digest` value or a key derived
  for another policy, which the old signature accepted and rebound. Every
  caller previously reached the native escape hatch
  `into_unbound_subject_key` here. The material may borrow from the
  principal; `deriver.policy()` reads the policy.

  ```rust
  // Before:
  HttpQuota::new(quota, policies, authenticate, move |principal, _peer, policy| {
      hasher.hash_for(policy, principal.id()).into_unbound_subject_key()
  })?;
  // After:
  HttpQuota::new(quota, policies, hasher, authenticate, |principal, _peer, subject| {
      subject.derive(principal.id())
  })?;
  ```

  A generic helper that calls `prepare` on a built `HttpQuota` names the new
  higher-ranked selector bound:

  ```rust
  // Before:
  K: Fn(&P, DirectPeer, &L::Policy) -> SubjectKey + Send + Sync + 'static,
  // After:
  K: for<'a> Fn(&P, DirectPeer, SubjectDeriver<'a, L::Policy>) -> DerivedSubject<'a, L::Policy>
      + Send
      + Sync
      + 'static,
  ```

  Stored counters: a selector that returned
  `hasher.hash_for(policy, material).into_unbound_subject_key()` and now
  returns `deriver.derive(material)`, with the same secret and normalized
  input, derives the same keys, so existing counters carry over. A selector
  that returned some other `SubjectKey`, such as
  `SubjectKey::from_digest(bytes)`, gets a new key once its bytes are
  hashed, and its counters restart. A counter is named by its policy
  fingerprint and subject key, not by its route, so with PostgreSQL storage
  the old and new keys are separate counters wherever both are charged:
  replicas on the old and new code during a rolling deploy, and any other
  route or native client that charges the same policy and subject with the old
  key. Where a subject must not regain its allowance at the cutover, stop
  every writer that charges the affected counters, wait from the last possible
  charge until their fixed windows expire or their GCRA buckets fully refill,
  and resume all of them with the new derivation.

  The `quota_service` example now awaits the supervisor's shutdown before
  returning any body error, as `process_owned` does, through the shared
  `examples/support.rs` `complete`, and imports native types through
  `batter::runlimit::{native, memory}` only.

- **Breaking:** `batter::runlimit::native_transport::http` (feature
  `runlimit-native-http`) reexports the reorganized `runlimit-http`, so its
  version-neutral items move out of `draft_11` to the namespace root:
  `HeaderField`, `EncodingError`, `MAX_POLICY_NAME_LENGTH` and
  `MAX_STRUCTURED_FIELD_INTEGER`, with no alias at the old paths. `QuotaState`
  stays at `draft_11::QuotaState`. The new `native_transport::http::draft_12`
  encodes the current `draft-ietf-httpapi-ratelimit-headers-12` fields and is
  the recommended module: its `service_limit` takes an `Allowance` and states
  only its exact available quota, so a denial has no `-12` `RateLimit` field
  and carries `Retry-After` instead. `draft_11` keeps byte-identical output for
  clients that still parse the expired `-11` revision. The facade's own
  documentation example, the native transport consumer test and the
  single-facade consumer now use `draft_12`. See the
  [native changelog](runlimit/CHANGELOG.md) for every call shape
  (`batter-39wm.9`).

  ```rust,ignore
  // Before:
  use batter::runlimit::native_transport::http::draft_11::{EncodingError, HeaderField, QuotaState};
  let (name, value) = batter::runlimit::native_transport::http::draft_11::service_limit("reads", denial)?;
  // RateLimit: "reads";r=0;t=60

  // After: shared items at the namespace root, the -12 wire format by module.
  use batter::runlimit::native_transport::http::{EncodingError, HeaderField, draft_11::QuotaState};
  let (name, value) = batter::runlimit::native_transport::http::draft_12::service_limit("reads", allowance)?;
  // RateLimit: "reads";a=4
  let retry_after = denial.retry_after().seconds(); // Retry-After: 60
  // Clients that still parse -11 keep `draft_11::service_limit`, unchanged.
  ```

- **Breaking:** the native PostgreSQL limiters reached through
  `batter::runlimit::postgres` and `batter_runlimit::postgres` take the schema
  their tables live in and pin every transaction's `search_path` to it
  (`batter-39wm.4`; details in `runlimit/CHANGELOG.md`). Pass the schema
  `migrate` previously ran in; another schema starts from empty counters.
  `AttemptRunner::new` passes its profile's one trusted schema itself:

  ```rust
  // Before
  let limiter = batter::runlimit::postgres::PostgresLimiter::new(pool);
  // After
  use batter::runlimit::postgres::{PostgresLimiter, PostgresSchema};
  let limiter = PostgresLimiter::new(pool, PostgresSchema::new("public")?);
  ```

  A check, cleanup or migration whose schema is missing, lacks `USAGE` or lets
  `PUBLIC` create in it now fails closed with `InvalidSchema` before any work,
  and `migrate` returns `runlimit_postgres::MigrateError`.

  A check, an attempt admission, a cleanup or a migration whose schema is
  missing, lacks `USAGE` or lets `PUBLIC` create in it now fails closed with
  `InvalidSchema` before any work; `AttemptRunner` reports a refused
  admission as `AttemptError::Admission(CheckError::InvalidSchema(_))`.
  `migrate` returns `runlimit_postgres::MigrateError`, and each limiter
  transaction costs one more round trip for the check and pin.
- **Breaking:** require a validated `PgSessionTimeouts` in
  `PgSessionProfile::new` and remove `PgSessionProfile::with_timeouts`
  (`batter-ndpi`;
  [ADR-010 assessment](docs/evidence/api-assessments/postgresql.md#session-profile-timeout-requirement-assessment-batter-ndpi)).
  `PgSessionProfile` previously stored `transaction_timeouts_ms: Option<(u32, u32)>`
  behind two constructors: the default-named five-argument `new` silently left
  `idle_in_transaction_session_timeout` and `transaction_timeout` undeclared
  and unverified, while `with_timeouts` enforced all four. The four server
  timeouts now live in the opaque validated `PgSessionTimeouts` value
  (`PgSessionTimeouts::new` for explicit bounds, `PgSessionTimeouts::disabled`
  when all four are explicitly `0ms`, with no `Default`), and
  `PgSessionProfile::new` takes `PgSessionTimeouts` as its fourth argument.
  `with_timeouts` is removed without a deprecated shim. Both `PgSessionProfile`
  and `PgSessionTimeouts` are exposed identically through `batter_sqlx`,
  `batter::sqlx`, `batter::runledger`, and `runledger_postgres`.

  **Breaking:** `runledger-tui` and the database-backed examples in
  `runledger-postgres` and `runledger-runtime` now set a 10s idle-in-transaction
  limit and a 60s total transaction limit. Earlier versions inherited both
  limits from PostgreSQL startup, role or database settings. The new values
  override tighter limits as well as longer or disabled ones.

  ```sh
  # Before, with both limits disabled, the startup schema check could succeed
  # even when its statements took more than 60s in total.
  runledger-tui --database-url "$DATABASE_URL"
  cargo run -p runledger-postgres --example enqueue_job
  cargo run -p runledger-runtime --example worker_binary

  # After, the same check can time out at 60s, before the TUI opens,
  # the example enqueues a job or the worker starts.
  runledger-tui --database-url "$DATABASE_URL"
  cargo run -p runledger-postgres --example enqueue_job
  cargo run -p runledger-runtime --example worker_binary
  ```

  PostgreSQL's English server log reports `terminating connection due to
  transaction timeout` or `terminating connection due to idle-in-transaction
  timeout`. See the [operator guide](runledger/README.md#operator-tui).

  ```rust,ignore
  // Before: five-argument `new` left both transaction timeouts undeclared.
  let profile = PgSessionProfile::new(
      "login",
      "serving",
      vec!["application".into()],
      Duration::from_secs(30),
      Duration::from_secs(5),
  )?;

  // After: declare all four bounds in `PgSessionTimeouts::new`, or use
  // `PgSessionTimeouts::disabled()` when all four are intentionally disabled.
  let timeouts = PgSessionTimeouts::new(
      Duration::from_secs(30),
      Duration::from_secs(5),
      Duration::from_secs(10),
      Duration::from_secs(60),
  )?;
  let profile = PgSessionProfile::new(
      "login",
      "serving",
      vec!["application".into()],
      timeouts,
  )?;

  // Or, when all four server timeouts are explicitly disabled (`0ms`):
  let profile = PgSessionProfile::new(
      "login",
      "serving",
      vec!["application".into()],
      PgSessionTimeouts::disabled(),
  )?;
  ```

  ```rust,ignore
  // Before: seven-argument `with_timeouts`.
  let profile = PgSessionProfile::with_timeouts(
      "login",
      "serving",
      vec!["application".into()],
      Duration::from_secs(30),
      Duration::from_secs(5),
      Duration::from_secs(10),
      Duration::from_secs(60),
  )?;

  // After: build `PgSessionTimeouts::new` and pass it to `PgSessionProfile::new`.
  let timeouts = PgSessionTimeouts::new(
      Duration::from_secs(30),
      Duration::from_secs(5),
      Duration::from_secs(10),
      Duration::from_secs(60),
  )?;
  let profile = PgSessionProfile::new(
      "login",
      "serving",
      vec!["application".into()],
      timeouts,
  )?;
  ```

- Add `crates/batter/tests/process_environment_ownership.rs`, which refuses a
  library read of the process environment outside the one declared seam, share
  the executable-root inventory with the panic-hook scan, and record the
  repository-wide explicit state-machine policy (`batter-j79l`, extracted from
  `batter-jkw6.3`).

- Fix `scripts/ci_plan.py` missing out-of-directory Rust sources loaded by
  `#[path = "..."]` or `include!`-family macros, and stop `push` runs from
  reusing an earlier verified-tree marker when package-closure discovery fails
  (`batter-yp77`, extracted from `batter-jkw6.59`).

- **Breaking:** refuse in-process requests that carry the adapter's own
  request records (`batter-nff2`, `batter-28kb`;
  [ADR-010 assessment](docs/evidence/api-assessments/http.md#in-process-entry-check-follow-up-assessment-batter-nff2-batter-28kb)).
  This is a runtime break: nothing stops compiling, but two request shapes
  that were served now get the sanitized 500 carrying `InProcessRefusal` on
  every call. The entry check of
  `batter_axum::low_level::RouterClient::request`, which
  `InProcessClient::request` and `batter_runlimit::http::TestClient::request`
  delegate to, looked only for Axum routing records. A map that kept Batter's
  own records with no Axum record left was accepted and lost the
  destination's completion event. When the map also carried the operational
  wrapper's marker, as the map of an `OPTIONS *` dispatch does after the
  caller removed its `OriginalUri`, or one captured behind
  `low_level::operational_http` around a service that is not a `Router`, the
  destination answered with the earlier request's correlation and no
  `x-request-id`; one captured behind `low_level::observe_http` alone got a
  fresh correlation. Through `TestClient` such a map was authenticated and
  charged. The check now also refuses a request carrying any of the adapter's
  private request records (at this change the quota record, observation
  state, operational marker, admission record, route-group gate record and
  browser credential record;
  the rustdoc of `InProcessClient::request` keeps the list), before the
  router or any application code is polled. The filter that strips those
  records for renderers and the new check are generated from one type list,
  so they cannot diverge. Public values copied by type, such as
  `CorrelationId`, are not refused, and a map captured behind
  `low_level::request_admission` alone, which carries only the public
  `OperationContext` and `RequestInterruptionResponder`, stays accepted; the
  rendered probes, fallback renderer, admission's failure and interruption
  renderers and caller-composed routers that
  receive its earlier, possibly cancelled, context are tracked as
  `batter-nff2.1`. No public signature changed.

  Newly refused, each with its replacement:

  ```rust,ignore
  // Before: a service behind one of `observe_http`, `operational_http`,
  // `operational_http_with_quota` or `request_scope` passed its live request
  // to the client whole, with no router involved. It was served; now refused.
  let response = client.request(arrival).await;

  // After: a fresh request from the arrival's own parts, with each
  // application extension copied by type. Under `nest` or `nest_service`,
  // `parts.uri` is the path below the mount.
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
  // Copy every other extension the destination reads, such as a served
  // outer router's `ConnectInfo<SocketAddr>` peer, the same way. An outer
  // `DefaultBodyLimit` cannot be copied: set it on the boundary's own routes.
  let response = client.request(next).await;
  ```

  ```rust,ignore
  // Before: a map with Batter's records and no Axum record left, such as an
  // `OPTIONS *` capture with its `OriginalUri` removed or a capture behind a
  // `low_level` wrapper around a non-Router service. It was served; now refused.
  earlier.remove::<OriginalUri>();
  *next.extensions_mut() = earlier;

  // After: copy each application extension by type.
  if let Some(label) = earlier.get::<Label>() {
      next.extensions_mut().insert(label.clone());
  }
  ```

  Unchanged, and now documented: a live request that an outer Axum router
  dispatched and a route, fallback or `nest_service` closure hands on whole
  was already refused for its routing records and takes the same rebuild;
  rebuilding is in-process composition, not serving; a hand-inserted
  `OriginalUri` is refused like an inherited one; and detection of Axum's
  records is verified for Axum 0.8.9 only, although the dependency
  requirement admits later 0.8 releases. The refusal's single ERROR event,
  for every refusal, now reads
  `in-process request refused: the request is not arrival-shaped` instead of
  `in-process request refused: its extensions carry routing state from an
  earlier dispatch`, so a log filter or alert on the old text must change.
  The reference service's request client has tests for both refusals it
  inherits.

- **Breaking:** rename the in-process refusal marker from
  `batter_axum::ReusedRoutingState` (and `batter::axum::ReusedRoutingState`)
  to `InProcessRefusal` (`batter-nff2`). The old name stated one cause and no
  longer fitted once the client also refused Batter's own records and a
  hand-inserted `OriginalUri`; the new one states the outcome. The old name
  was added on master by the `batter-oj37` entry below and never released, so
  this cut affects only code written against unreleased master, which stops
  compiling. No deprecated alias is kept: the name was never released, and
  the hard-cut rule keeps none in any case. The marker's rustdoc carries a
  `Migration:` sentence naming the old type. A public-API surface diff
  against master finds that removal, the matching addition and no other change
  ([output](docs/evidence/public-api-diff-2026-10-09/in-process-refusal-2026-11-20.txt)).
  The entries below use the new name.

  ```rust,ignore
  // Before, on unreleased master only:
  response.extensions().get::<batter::axum::ReusedRoutingState>()
  // After:
  response.extensions().get::<batter::axum::InProcessRefusal>()
  ```

- Stop non-yielding fixture tests from counting child startup against bounds
  that measure something else (`batter-hiuu`, `batter-hiuu.1`). Parent-unwind
  cleanup is now timed from observed startup evidence, with a separate
  spawn-to-cleanup bound below the ten-second child emergency exit; the
  parent-pipe-closure exit window starts at closure, and its exact exit code
  still separates it from the emergency exit. The early-kill control's deadline
  now follows its recorded kill request, which must lie between independent
  clock samples taken around the kill. The emergency-exit hang guard follows
  the blocked child's captured startup evidence, which follows spawning the
  emergency thread; only the unlaunched child, which emits none, adds the
  startup allowance.

- Upgrade the pinned Rust toolchain and every package minimum to 1.100.0
  (`batter-08il`), including CI, generated consumers and the at-rest portability gate.

- **Breaking:** refuse reused Axum routing state in Runlimit's in-process
  test transport (`batter-gp93`;
  [ADR-010 assessment](docs/evidence/api-assessments/http.md#runlimit-in-process-routing-state-assessment-batter-gp93)).
  `batter_runlimit::http::PreparedHttp::in_process` returned a `TestClient`
  that dispatched its own prepared router, so it did not inherit the
  `InProcessClient` entry check below. A request built from a whole extension
  map cloned inside an earlier protected handler was authenticated and charged
  one native quota unit before `Path<u64>` answered 500 with the inherited
  captures, and inherited observation state suppressed its completion event.
  The check, the refusal and the marker removal now live once, in the new
  `batter_axum::low_level::RouterClient` (also
  `batter::axum::low_level::RouterClient`), an in-process transport over a
  caller-composed router that prepares it once with `Router::with_state(())`.
  `InProcessClient` and `TestClient` both delegate to it. `TestClient::request`
  still replaces the request's peer with the synthetic one, then refuses such a
  request at entry, before lifecycle admission, authentication, the quota
  check, a public probe or any handler: the response is
  `render_infrastructure_failure(HttpFailure::Internal, None)` carrying
  `InProcessRefusal`, with one static ERROR event, no completion event, no
  `x-request-id` header and no consumed quota. The marker is removed from every
  dispatched response. At this change the check detected Axum routing records
  only; the `batter-nff2` entry above closes the residual it left for a map
  that keeps Batter's own records. `RouterClient` establishes nothing about its router's
  composition, has no crate-root alias and has no conversion into
  `InProcessClient` or back into a `Router`. The change adds `RouterClient` and removes no name, so it
  needs no deprecated shim; public signatures are unchanged.
  `batter-runlimit` no longer declares `tower` as a normal dependency; its
  `axum` feature still selects Axum, which depends on it. Behavior change: a
  `TestClient` request whose extension map came from a dispatched request is
  now refused.

  ```rust,ignore
  // Before: the whole map of an earlier dispatch, including its routing records.
  let mut next = Request::builder().method("POST").uri("/view/9").body(Body::empty())?;
  *next.extensions_mut() = earlier.clone();
  let response = client.request(next, peer).await; // now refused: InProcessRefusal

  // After: a fresh request with each application extension copied by type.
  let mut next = Request::builder().method("POST").uri("/view/9").body(Body::empty())?;
  if let Some(label) = earlier.get::<Label>() {
      next.extensions_mut().insert(label.clone());
  }
  let response = client.request(next, peer).await;
  ```

- **Breaking:** refuse `batter-axum` in-process requests that reuse Axum
  routing state (`batter-oj37`;
  [ADR-010 assessment](docs/evidence/api-assessments/http.md#in-process-routing-state-reuse-assessment-batter-oj37)).
  `InProcessClient::request` forwarded a request built from a whole extension
  map cloned inside an earlier dispatch, and pinned Axum 0.8.9 treated the
  inherited records as outer-router state: `Path` extraction answered 500 or
  read another route's captures, an inherited invalid UTF-8 capture made a
  valid path answer 400, `MatchedPath` and the completion event's `route`
  gained the earlier pattern as a prefix, and inherited Batter state suppressed
  the destination's request span and completion event. The client now checks,
  at entry and before the router, any layer or any handler is polled, for the
  path-parameter record that `RawPathParams` reads, `MatchedPath`, `NestedPath`
  and `OriginalUri`; any one refuses the whole request, and nothing is
  stripped. A refusal returns `render_infrastructure_failure(HttpFailure::Internal,
  None)` carrying the new `InProcessRefusal` response extension (also
  `batter::axum::InProcessRefusal`), which has no public constructor, and
  emits one ERROR event with a fixed message and no request field; it has no
  completion event and no `x-request-id` header. The client removes that
  extension from every response it dispatched, so a marker a handler copied
  or forwarded never leaves `request`. Application extensions such
  as `ConnectInfo` are still accepted untouched. The reference service's
  request client inherits the refusal by delegating, and
  `batter_runlimit::http::TestClient` shares it through
  `low_level::RouterClient` (entry above). Public signatures are unchanged.
  Behavior change: a request whose extension map came from a dispatched
  request is now refused.

  ```rust,ignore
  // Before: the whole map of an earlier dispatch, including its routing records.
  let mut next = Request::builder().uri("/view/9").body(Body::empty())?;
  *next.extensions_mut() = earlier.clone();
  let response = client.request(next).await; // now refused: InProcessRefusal

  // After: a fresh request with each application extension copied by type.
  let mut next = Request::builder().uri("/view/9").body(Body::empty())?;
  if let Some(label) = earlier.get::<Label>() {
      next.extensions_mut().insert(label.clone());
  }
  let response = client.request(next).await;
  ```

- Outbound HTTP: give each DNS candidate a one-second minimum within the shared
  setup deadline, avoiding tiny attempt windows caused by long answer lists.
  Earlier stalled candidates can still exhaust the shared budget before a
  healthy later address is tried.
  Add opt-in connection, resolver-queue and response-buffer measurements.

- `batter-axum` route-group admission discards the gate and browser
  credential records a request arrived with, and the private gate record joins
  the in-process client's entry refusal list (`batter-nff2` above). Rebuilding
  a request by copying public extensions by type preserves those extensions
  while the destination group records its own gate and browser decisions.
  The `batter-flags` operator command releases its
  runtime without waiting for blocking work, so a stalled host-name lookup
  cannot delay process exit after command settlement or an unwinding panic.

- Flags (unreleased packages, so no migration applies; `batter-jkw6.59`):
  `PooledStore::submit` honours its interrupt while the write's connection is
  acquired and its transaction begins, so a signal no longer waits out an
  exhausted pool. A write of a toggle variant other than `on` or `off` is
  refused as `Refusal::NotAToggleVariant` (`not_a_toggle_variant`) even when
  no Live or Silent process declares the key. `Refusal::InvariantsUnjudged`
  and `Deferral::unjudged` carry `UnjudgedCatalogs`, which counts undecodable
  manifests apart from catalogs over the four-held-governor limit; the
  operator command suggests an upgrade only for the first. `history` past the
  `bigint` range runs the read guard before answering with an empty page.
  Fleet reads and a write's declarer check classify every row at one
  statement instant. `batter-flags fleet --version` groups Live processes by
  snapshot source too, and releasing a switch counts declarers whose floor
  sample lists it apart from those whose sample overflowed. The last-good
  file's directory check uses a fresh probe name per attempt, so a probe left
  by a crash no longer fails startup; the file is opened without blocking and
  judged on the opened descriptor; a key repeated by an absent entry refuses
  the file; encoding stops at the 1 MiB limit; and a confirming refresh no
  longer copies the fetched rows. A view captured outside any span emits its
  evaluation events as root events. The CI planner counts Rust sources a job's
  packages load by path from outside their directories, and runs every job,
  reusing no earlier verification, when either job's inputs are unknown.

- Flags (unreleased packages, so no migration applies; `batter-jkw6.60`):
  replaying a pin whose variant requires settings the replaying process
  recorded as absent is refused as `PinRejection::RequiresSettingsAbsent`
  (`ErrorCause::PinRequiresSettingsAbsent`, `error.type` `general`), so
  `JobFlags::resolve_pinned` never honours a variant the process cannot serve.
  A write reads its key's declarations, declaring processes and their catalogs
  in one statement, so a build publishing mid-write is judged by the flip
  policy, the decoding and archive gates, the invariant judgement and the
  declarer count alike. A fleet read classifies liveness at its transaction's
  start, before its snapshot, so a heartbeat renewed after the snapshot cannot
  make a Live process read Silent. A stop waits for a heartbeat of the same
  process that is still committing, through a transaction advisory lock on the
  process id, instead of reporting `NotRegistered` beside a row that commits
  Live. `CatalogBuilder::retired` refuses a migration note containing NUL
  (`BuildError::MigrationNoteContainsNul`), and manifest decoding refuses one,
  because the store's `jsonb` cannot hold it. `batter-flags kill ... release`
  warns about settings floors when the switch was already released. A refresh
  keeps the store's read whole instead of copying every row each poll.
  `scripts/check_flags_workspace.py` reads dependency declarations from
  `cargo metadata` and no longer needs Python 3.11's `tomllib`.

- Flags (unreleased packages, so no migration applies; `batter-jkw6.61`):
  a kind listed in a flag's `pinned_by` records the enabling variants whose
  settings it lacks too (`BaseBuilder::settings_absent` accepts it), so its
  replay refuses such a pin as `RequiresSettingsAbsent` without requiring the
  settings at startup. A process outside an `only_in` flag's class refuses a
  pin of any variant but the code default as `PinRejection::OutsideClass`
  (`ErrorCause::PinOutsideClass`, `error.type` `general`); declared
  resolution records the restriction with the new
  `BaseBuilder::outside_class`. `Fleet::rollout` counts a report above the
  head as behind, never as reached. A write numbers itself from the same
  statement that reads its declarers, and a key with no row takes its shape
  from a running declarer before a retained catalog. A second forward
  migration adds the `(flag_name, version)` audit index
  (`INDEX_AUDIT_BY_FLAG_SQL`; the required schema revision stays 1), keyed
  history uses its own statement, and `PooledStore::recent_history` reads a
  key's newest page. `batter-flags history <key>` shows that page and warns
  when older events are retained; `--after <version>` walks them forward.

- `batter_axum::GateView` (and so `batter_flags::http::AdmittedFlags`)
  extracted where no gate of the route's group captured its value still
  rejects with the sanitized 500, and the completion event now carries
  `gate_outcome="unmatched_view"`, telling the wiring error apart from a server
  fault (`batter-jkw6.57`). A compile-time pairing is not offered: it would
  need a gate-owned router state, and `State<AppState>` could then not be
  extracted beside it. The observation's gate fact is an explicit enum.

- `batter_core::settings::SettingsSource` records whether any layer was
  narrowed by `select_dedicated` or `select_environment`
  (`SettingsSource::selection()`, `SettingsSelection::{Captured, Selected}`);
  `overlay` keeps `Selected` from either layer (`batter-jkw6.53`).
- Add `batter_sqlx::low_level::PgAtomicTransaction::commit_until(deadline,
  interrupt)` and `batter_sqlx::PgCommitError`. The interrupt and the absolute
  deadline stop continuity validation, and the deadline is checked again
  immediately before COMMIT is sent: `Interrupted`, `DeadlineBeforeCommit` and
  `Validation` mean nothing committed. Once COMMIT is sent only its result or
  the deadline ends the wait, and `AcknowledgementDeadline` or `Unconfirmed`
  leaves the outcome unknown. `commit` is unchanged. The unreleased
  `commit_unless` and `PgCommitStop` are removed: an outer timeout around them
  could not tell expiry before COMMIT from a lost acknowledgement. Replace
  `tx.commit_unless(interrupt)` with `tx.commit_until(deadline, interrupt)`
  (`batter-jkw6.64`).
- Add `batter_core::registration::Registration::check_names`, which checks
  component and finalizer names against the target before anything is
  registered, so a helper that registers several pieces installs all of them or
  none (`batter-jkw6.51`).
- **Breaking:** add `batter_core::periodic::register_skippable_in` and
  `PeriodicOutcome`: a run registered there returns `Ok(PeriodicOutcome::Ran)`
  or `Ok(PeriodicOutcome::Skipped)`, and a skip is counted in the new
  `PeriodicSummary::skipped` and the completion report, never as a success, and
  never acknowledges first-success startup (`batter-jkw6.50`).
  `register_periodic_in` is unchanged. The new
  public field breaks a struct literal or exhaustive pattern of
  `PeriodicSummary`, which is not `#[non_exhaustive]`. No shim: a field cannot
  be added behind a deprecation, and a pattern ending in `..` keeps compiling.

  ```rust,ignore
  // Before:
  let PeriodicSummary { invocations, succeeded, recoverable_failures, deadline_exceeded,
      stop_interrupted, unsampled_failures, saturated, first_failure, last_failure,
      terminal_failure, acknowledged, completion } = summary;
  // After: name `skipped`, or end the pattern in `..`.
  let PeriodicSummary { invocations, succeeded, skipped, .. } = summary;
  ```
- Add experimental typed flags and kill switches
  ([ADR-016](docs/adr/016-typed-flags-control-plane.md), `batter-jkw6`), through
  the facade's `flags`, `flags-postgres`, `flags-axum`, `flags-runledger` and
  `flags-test-support` features and the `rollout` example
  (`required-features = ["flags-postgres"]`). The four packages are new and
  unreleased, so this entry describes them as they are; no migration applies.

  Catalog (`batter-flags-core`, no Batter dependency):
  `CatalogBuilder::new(prefix, kind, class)` names the first process kind and
  environment class, so `build` cannot fail; release and mode declarations
  track `only_in` and `governed_by` as set-once type states. Snapshots publish
  or hold rows one by one, evaluation is clock-free, and
  `SnapshotView::pin` returns `Result<Pinned<V>, Unpinnable>`, refusing an
  error decision. One `low_level::Publisher` owns the published `Record`: it
  refuses a regression before judging rows, carries the kill-switch states it
  serves, and admits the last-good file only through `Publisher::restore`.
  `low_level::gate_switch` reads a switch the view cannot answer for as
  `Tripped`.

  Declared mode and gates (`batter-flags`): `declared::resolve` reads the
  root's captured `SettingsSource` once, refuses a narrowed one with
  `DeclaredError::NarrowedSource`, and judges a governed flag at its code
  default while its switch resolves engaged. HTTP route-group, job and
  periodic gates each evaluate one captured view; a gated periodic skip is
  core's `PeriodicSummary::skipped`. `Flags::flagged(inner, awaiting)`,
  `gated_direct` and `gated_workflow_step` build job handlers. Before the
  first publication a `gated_direct` job returns a continuation after
  `awaiting` and spends no attempt, whatever its tripped policy; a
  `gated_workflow_step` job and a `flagged` job spend an attempt.
  `test::TestFlags` is behind `test-support` (the facade's
  `flags-test-support`).

  Store (`batter-flags-postgres`): audited compare-and-set writes in a
  dedicated `flags` schema with ordered refusals, `WritePolicy` (coordinated
  flips and invariant holds, judged inside the write's transaction) and a
  `Deferral` on written outcomes; paged `history` (`HistoryPage`,
  `Continuation`); archive and restore; a `ProcessPresence` bound to the store
  that issued it; pruning and the fleet view. `load`, `preflight`, `keys`,
  `key`, `history` and the fleet reads refuse a standby and an unusable schema
  in their own snapshot. `PooledStore::migrate`
  refuses a search path that resolves into `flags`
  (`ErrorClass::SearchPath`) before anything is migrated. A committed write
  notifies nobody: processes see it at the first refresh that starts after the
  commit, at most the longer of the poll interval and the refresh run budget,
  plus one more run budget (derived from the serial schedule; no test measures it). After a point-in-time restore or a failover to an older
  head, a write made once running processes have heartbeated against the
  restored database is numbered above the highest version any Live
  control-plane process reports, so those processes, which refuse the lower
  head as `Regressed`, apply it at their next refresh without a restart;
  versions then skip from the restored head to above the fleet. One write moves
  the counter by at most `MAX_VERSION_JUMP` (1,000,000), which the counter
  guard enforces and beyond which a report is ignored.

  Control plane (`batter-flags` with `postgres`): `control_plane::register_in`
  checks every input and name first, then registers `flags.refresh`,
  `flags.presence` and `flags.presence_prune` and the
  `flags.presence.stopped` finalizer on the application's registered pool; it
  refuses a pool whose cleanup it cannot bind to the target and a base an
  engaged governing switch would leave breaking an invariant
  (`RegisterError::GovernedInvariant`). `RegisteredFlags::status()` returns a
  `SnapshotStatus` of `loader`, `served` and `latest_read`;
  `LoadPolicy::with_last_good` keeps a last-good file whose state
  `last_good()` reports as `LastGoodStatus`. `grants::grant_fragment` takes a
  `FlagsGrant` built from a `FlagsRole` or at least one `FlagsOperation`. The
  `batter-flags` operator command (`publish = false`) writes through the
  store.

- Fix `batter-axum` plain HTTP registration (`AssembledHttp::register_in`,
  `low_level::register_http` and `register_http_in`) rebuilding the application
  router for every accepted connection. Serving a bare `Router` made pinned
  Axum 0.8.9 clone and re-prepare it per connection, reapplying every lazily
  mapped layer; the make-service now prepares it once, as the connect-info path
  already did. Public signatures are unchanged. Behavior change: an application
  `Layer::layer` runs once before serving instead of once per connection, so
  state a layer creates when built is now shared by every connection. Axum
  still builds a `Router::layer` layer separately for each route and method.
  For example, tower's `ConcurrencyLimitLayer::layer` creates a new semaphore,
  so that layer over handler routes previously gave each connection its own
  limit; each route and method now has one limit shared by all connections.
  Neither was one server-wide limit: use `GlobalConcurrencyLimitLayer` or a
  shared semaphore for an aggregate limit.
  `batter_runlimit::http::PreparedHttp::in_process` likewise prepares its
  router once instead of on every `TestClient::request`, matching its served
  registration (`batter-70qx`).

- **Breaking:** fix a supervisor with no critical component and no
  finite-work capacity publishing `Ready` before it drained with
  `ShutdownCause::EmptySupervisor`.
  Admission now closes before its driver counts as started. Public signatures
  are unchanged. Behavior change: for such a service
  `StartingService::into_ready` returns `Err` and `ServiceObserver::wait_ready`
  and `ServiceCompletion::readiness` report
  `ServiceReadinessError::StoppedBeforeReady`, where they previously reported
  success for a service already draining as a configuration failure
  (`batter-70qx`).

  ```rust,ignore
  // Before: Ok for a supervisor with nothing to run, already draining.
  let supervisor = Supervisor::new(budget);
  // After: that readiness is Err(StoppedBeforeReady); register a critical
  // component, or give the supervisor finite-work capacity.
  let supervisor = Supervisor::with_process_capacity(budget, ProcessCapacity::new(8)?);
  ```

- Remove dependency declarations nothing used: the `sqlx` normal dependency and
  a duplicate `serde_json` dev-dependency of `batter-runledger`, the `rt` feature
  of `tokio-util` in `batter-core`, and the `toml` and `tempfile`
  dev-dependencies of `runledger-postgres`. `batter-sqlx`'s `test-support`
  feature now declares the Tokio `sync` feature it uses, and `batter-otlp`
  forbids unsafe code at its crate root like the other Batter crates. Correct
  the SQLx verifier README examples, which still called three removed
  boolean-parameter constructors (`batter-70qx`).

- **Breaking:** zero the response-body storage `batter-outbound-http`
  allocates before releasing it: after `TooLarge` and every `Body::Failed`,
  when an exchange future is dropped, when growth replaces an allocation, and
  when the last `Bytes` clone or slice of a `Body::Complete` is released
  (`batter-53nf`).
  Public signatures are unchanged, so callers compile as before. Behavior change:
  a returned body is never uniquely owned, even through its only handle.
  `try_into_mut` now always returns `Err`, so code that unwraps it panics, and
  `Vec::from` and `BytesMut::from` always copy, leaving that copy for the caller
  to wipe. A completed body also keeps the allocation it grew into, at most twice
  its length, instead of being shrunk. Hyper, rustls and kernel buffers, response
  headers and request bodies are not covered.

  ```rust,ignore
  // Before: reclaimed the allocation when this was the only handle.
  let owned = bytes.try_into_mut().unwrap(); // now always Err, so this panics
  // After: copy, and wipe the copy when done with it.
  let owned = bytes.to_vec();
  ```

- Preserve nested HTTP interruption outcomes in response-construction telemetry,
  including deadline expiry before bulkhead execution starts. Carry classification
  and response in `operation::low_level::ResolvedOutcome`, driven by the additive
  `run_resolved_value` seam. Retain the exact response and filtered correlation,
  and consume interruption evidence within one admission boundary. All policy
  renderer callbacks return a private sanitized response, clearing recycled
  evidence from failures, browser rejections, probes and unmatched fallbacks
  (`batter-q1jl`).

- Add `RequestDraft::trailing_slash()` for provider endpoints whose exact path
  ends in `/`. Segment validation, escaping and the origin root are preserved.

- Own reference-worker interruption evidence inside exchange execution, remove
  caller-set progress markers and constrain recovery actions to unresolved
  source states. Represent the phased job adapter's private execution state
  explicitly instead of combining optional payload and settlement flags
  (`batter-f9kq.8`). Public APIs and persisted protocol states are unchanged.

- Add explicit late-value settlement to `PhasedJobHandler`: the adapter issues
  `LateJobFinalization` only for clean successful work returns after the work
  deadline and accepts recovery only after checked settlement within native
  authority. Existing handlers retain strict success semantics. The reference
  worker shares its normal Action settlement, so acknowledged late confirmation
  and denial return success even on a last attempt (`batter-f9kq.5`). This API is
  additive; no deprecated shim or public hard cut is needed.

- Preserve callback return values and errors alongside destruction panics in
  borrowed job phases. Validate finalization reserves before registration with
  the core-owned `OperationPhases::validate_reserve` check. The reference worker
  keeps phase panics non-retryable and reloads an interrupted dispatch fence
  before selecting its final-state transition (`batter-f9kq.3`).

- **Breaking:** remove `Bulkhead::enter`; raw permit acquisition is no longer
  public. Use `run` for async work, `run_resolved` when application-retained
  outcomes must be resolved before telemetry, and `run_blocking` for blocking
  closures. Every consumer migrates; no deprecated shim is retained because it
  would restore early permit release and unchecked post-admission work
  (`batter-f9kq.1`).

  ```rust,ignore
  // Before: callers own the permit lifetime and post-admission checks.
  let permit = bulkhead.enter(&context, Admission::Wait).await?;
  let value = work(&context).await?;
  drop(permit);
  // After: capacity covers the entire future and its destruction.
  let value = bulkhead.run(&context, Admission::Wait, "work",
      |scope| async move { work(&scope).await }).await?;

  // Before: hand off the raw permit to a blocking closure.
  let permit = bulkhead.enter(&context, Admission::Wait).await?;
  let value = tokio::task::spawn_blocking(move || {
      let _permit = permit;
      calculate()
  }).await?;
  // After: the library owns the handoff and its exhaustive outcomes.
  let value = bulkhead.run_blocking(&context, Admission::Wait, calculate).await?;

  // Before: move a permit acquired by the request into a process task.
  let permit = bulkhead.enter(&context, Admission::Reject).await?;
  process.try_spawn("refresh", move |_| async move {
      let _permit = permit;
      refresh().await
  })?;
  // After: the process task owns the entire bounded run.
  // Application policy: refusal/interruption are nonfatal receipt values.
  // Keep and inspect the receipt for those outcomes; fatal work still drains.
  let receipt = process.try_spawn("refresh", move |_| async move {
      match bulkhead.run(&context, Admission::Reject,
          "refresh", |_| refresh()).await {
          Ok(value) => Ok(Ok(value)),
          Err(BulkheadError::Operation(OperationError::Failed(fatal))) => Err(fatal),
          Err(BulkheadError::NotAdmitted(reason)) =>
              Ok(Err(BulkheadError::<std::convert::Infallible>::NotAdmitted(reason))),
          Err(BulkheadError::Operation(OperationError::Interrupted(reason))) =>
              Ok(Err(BulkheadError::Operation(OperationError::Interrupted(reason)))),
      }
  })?;
  ```

- **Breaking:** remove public `batter_runledger::job_phases` and
  `batter::runledger::job_phases`. Register `PhasedJob::new(handler, reserve)?`
  with a `PhasedJobHandler`; the native invocation owns both callbacks and
  borrowed execution services remain available in each. The required failure
  classifier receives both outcomes and cannot return success. No deprecated
  shim is retained because returning a phase pair restores skipped or reordered
  finalization (`batter-f9kq.2`). The former `Duration::ZERO` mode is also
  removed from this protected handler path: choose a positive reserve for
  final-state recording. The lower-level core `split_finalization` remains
  available for callers that explicitly own manual phase sequencing.

  ```rust,ignore
  // Before: manual sequencing could skip finalize on the early `?`.
  let phases = job_phases(execution, reserve)?;
  let value = work(phases.work(), execution).await?;
  finalize(phases.finalization(), execution, value).await
  // Before, zero selected no reserve on the manual path:
  let phases = job_phases(execution, Duration::ZERO)?;
  // Before: owned callbacks required a separately managed operation owner.
  let running = job_phases(execution, reserve)?
      .into_operation(work, finalize).start();
  running.wait().await
  // After, for both shapes: implement the two callbacks and failure policy.
  #[async_trait]
  impl PhasedJobHandler for Handler {
      type Output = Value;
      type Error = DomainError;
      fn job_type(&self) -> JobType<'static> { JOB }
      async fn work(&self, scope: JobWork<'_>, payload: serde_json::Value)
          -> Result<Value, DomainError> {
          work(scope.context(), scope.execution(), payload).await
      }
      async fn finalize(&self, scope: JobFinalization<'_, Value, DomainError>)
          -> Result<JobCompletion, DomainError> {
          finalize(scope.context(), scope.execution(), scope.work()).await
      }
      fn failed(&self, failure: PhasedJobFailure<Value, DomainError>) -> JobFailure {
          classify_failure(failure)
      }
  }
  let catalog = JobCatalog::new().handler(PhasedJob::new(Handler, reserve)?);
  // After, including former zero-reserve callers:
  let catalog = JobCatalog::new().handler(
      PhasedJob::new(Handler, Duration::from_millis(500))?);
  ```

- Direct facade consumers to owned work/finalization and supported native acquisition;
  identify manual phase and cleanup registration obligations at the selection points.

- Remove Testcontainers and `astral-tokio-tar` from Runledger test support and the
  optional facade test-support graph by using Bollard directly. Preserve the
  existing PostgreSQL 18 fixture API, Docker cleanup and keep policy
  (`batter-z6nw`, X286).

- **Breaking:** protected PostgreSQL construction now requires an explicit session
  profile and returns a `PgProfiledPool`. Runledger consumes a clone of that pool
  through `RunledgerDatabase::from_profiled`; it no longer constructs a second
  canonical pool. One reserved finalizer closes every view (`batter-nhu5`).

  ```rust,ignore
  // Before: unprofiled pool, or independently constructed profiled owners.
  let pool = pool_in(slot, options, connection);
  let app = PgProfiledPool::connect(connection, profile, 4).await?;
  let app = PgProfiledPool::connect_lazy(connection, profile, options)?;
  let jobs = RunledgerDatabase::connect(connection, profile, 4).await?;
  let jobs = RunledgerDatabase::connect_lazy(connection, profile, options)?;
  register_pool_close(&mut supervisor, "postgres.pool", &pool)?;

  // After: acquire inside protected startup/command, before any await.
  let app = pool_in(scope.reserve_cleanup("postgres.pool")?,
      options, connection, profile)?;
  let jobs = RunledgerDatabase::from_profiled(app.clone())?;
  // app.pool() and jobs.pool() share capacity, policy and registered closure.

  // Reference example helper, before -> after:
  let db = database::configured(connection, options)?;
  let db = database::configured(scope.reserve_cleanup("postgres.pool")?, connection, options)?;
  // Caller-owned fixtures explicitly use database::low_level_configured(connection, options).
  ```

  Explicit standalone native ownership remains available with the same argument
  and result shapes under deliberately weaker names:

  ```rust,ignore
  // Before -> after (caller still owns cancellation and awaited cleanup):
  PgProfiledPool::connect(connection, profile, capacity).await?;
  batter_sqlx::low_level::connect_profiled_pool(connection, profile, capacity).await?;
  PgProfiledPool::connect_lazy(connection, profile, options)?;
  batter_sqlx::low_level::connect_profiled_pool_lazy(connection, profile, options)?;
  RunledgerDatabase::connect(connection, profile, capacity).await?;
  runledger_postgres::low_level::connect_database(connection, profile, capacity).await?;
  RunledgerDatabase::connect_lazy(connection, profile, options)?;
  runledger_postgres::low_level::connect_database_lazy(connection, profile, options)?;
  pool_in(slot, options, connection);
  batter_sqlx::low_level::pool_in(slot, options, connection);
  register_pool_close(&mut supervisor, "pool", &pool)?;
  batter_sqlx::low_level::register_pool_close(&mut supervisor, "pool", &pool)?;
  ```

  No deprecated shims: the old canonical constructors/paired registration permit
  use before cleanup publication, and the old `pool_in` lacks mandatory session
  policy. The native-hook escape path preserves arbitrary callbacks. Profiled
  hooks replace them; declare authority in the profile. Runledger still rejects
  fallback schemas. Separate roles require separate pools. This is a source-only
  migration: no database migration, baseline deployment or staged rollout.


- **Breaking:** managed-object manifests require an explicit positive
  `ManagedRevision` (`batter-ofom`). A locked ledger rejects lower revisions and
  equal revisions with different content; identical reapplication remains allowed.
  Receipts expose the committed revision and verification checks it separately
  from the content digest.

  ```rust,ignore
  // Before:
  let manifest = ManagedObjectManifest::new(ledger, policy, objects, retirements)?;
  // After: choose a monotonically increasing application release number.
  let revision = ManagedRevision::new(42).expect("positive signed-bigint revision");
  let manifest = ManagedObjectManifest::new(revision, ledger, policy, objects, retirements)?;
  ```

  Existing five-column ledgers require a baseline release with the same manifest
  digest. Its transaction adds `release_revision`; older library builds then
  refuse the six-column shape. Deploy the baseline before changing managed
  content. Rolling back content requires a new, higher revision. SQLx migrations
  run before this guard and may already have committed when apply is refused.
  No deprecated constructor shim is retained: inferring a revision would restore
  unordered writes, and Rust cannot overload `new` by arity.

  `ManagedApplyError::Release(ManagedReleaseError)` and
  `FindingKind::ManagedObjectRevisionMismatch` add exhaustive outcomes. Extend
  existing exhaustive matches (their other arms remain unchanged):

  ```rust,ignore
  // Before:
  match error { /* all previous ManagedApplyError arms */ }
  match finding.kind { /* all previous FindingKind arms */ }
  // After:
  match error {
      ManagedApplyError::Release(reason) => handle_release_refusal(reason),
      /* all previous ManagedApplyError arms */
  }
  match finding.kind {
      FindingKind::ManagedObjectRevisionMismatch => reject_stale_release(),
      /* all previous FindingKind arms */
  }
  ```

  No shim can preserve an old exhaustive match while exposing these new states;
  mapping them to an unrelated error would hide the release decision. See
  [the release-fence evidence](docs/evidence/managed-release-fence-2026-11-05.md).

- **Breaking:** replace both single-intent pool readers with
  `PgIntentScope::reconcile_job_enqueue_intent` (also available in queue and
  policy scopes). The result is exhaustive `IntentReconciliation`, with opaque
  metadata and a required same-scope job for `Promoted`. Choose an exact
  `JobScope`; an absent result never proves rollback or permits replay.

  ```rust,ignore
  // Before: legacy optional organization, or explicit read scope.
  let row = get_job_enqueue_intent_by_id(pool, Some(org), id).await?;
  let row = get_job_enqueue_intent_by_id_with_scope(
      pool, JobReadScope::Organization(org), id).await?;
  // After: both call shapes use the transaction owner and exact scope.
  let evidence = run_atomic(database, async |mut tx| {
      tx.reconcile_job_enqueue_intent(JobScope::Organization(org), id).await
  }).await?;
  match evidence {
      IntentReconciliation::NotFound => { /* retain uncertainty */ }
      IntentReconciliation::Retained(intent) => match intent.state() {
          IntentCorrelationState::Pending => { /* await promotion */ }
          IntentCorrelationState::Conflicted => { /* resolve application conflict */ }
          IntentCorrelationState::Promoted(job) => { let _ = job.id(); }
      },
  }
  ```

  `None`/`Admin` no longer provides a wildcard single-intent lookup: authorize
  `JobScope::Global` or `JobScope::Organization(id)` explicitly. Administrative
  list APIs remain separate. No deprecated shim is supplied: the old pool/full-row
  form bypasses owned transaction continuity and the restricted metadata contract.
  Add `RunledgerOperation::IntentReconciliation` to the role's grant selection;
  it needs only selected metadata columns. No database migration, baseline deploy
  or staged persisted-data rollout is required (`batter-hw3k`).

- Add `OperationContext::run_tracked`, whose exhaustive `TrackedOperationError`
  separates opaque `NotStarted` evidence from interruption after factory
  invocation. Add `child_until(Instant)` for a parent-clamped absolute child
  deadline, including already elapsed instants. Existing `run` and
  `run_resolved` behavior and precedence remain unchanged. Reference provider
  dispatch uses the evidence to classify a refused call as known non-dispatch
  (`batter-2hqe`).

- Add `service::start_with_readiness` for an optional absolute readiness deadline
  and single-use typed startup-output delivery. The lifecycle refuses late Ready
  transitions; deadline expiry requests drain without a consumer timer. Owners
  and observers expose current status and retained first-readiness evidence.
  Failed output delivery retains full service/diagnostic completion, including
  rejected-output destruction failures. Existing `service::start` callers keep
  their unit-output API (`batter-m9rp`).

- Keep unread phased-operation results under their producer tracing context even
  after publication ends. Only a completed wait transfers shared result
  destruction to caller ownership; observer cloning and waiter cancellation do not.

- Add `operation::PhasedOperation` and `OperationPhases::into_operation` for
  library-owned work/finalization sequencing, independent typed evidence and
  work-only owner cancellation (`batter-jxj2`). Native invocation clocks and
  parent cancellation are preserved. Scoped-dispatch coverage and Runledger
  guidance were added in `batter-17fe`; `batter-rtxb` completes the assessed
  outcome-proof and supported-acquisition redesign below.

- **Breaking:** phased completion now returns opaque success or failed-report
  proofs (`batter-rtxb`). Both `RunningPhasedOperation::wait` and
  `PhasedObserver::wait` return `PhasedSuccess<T, U>` on success; it holds the two
  accepted values directly. `PhasedFailure::Report` now carries
  `FailedPhasedReport<T, E, U, F>`, replacing `SharedPhasedReport`. Both observers
  share their retained values without requiring domain `Clone`.

  ```rust,ignore
  // Before: either owner's or observer's wait returned a general report.
  let report: SharedPhasedReport<_, _, _, _> = running.wait().await?;
  assert!(report.is_success());
  let work = report.work().result().unwrap();
  let finalized = report.finalization().result().unwrap();
  // After: checked success needs no repeated classification or unwrap.
  let success: PhasedSuccess<_, _> = running.wait().await?;
  let work = success.work();
  let finalized = success.finalization();

  // Before: a general report could even be wrapped as failure.
  let failure = PhasedFailure::Report(report);
  // After: only failed evidence from the runner can occupy this variant.
  match running.wait().await {
      Ok(success) => consume_success(success.work(), success.finalization()),
      Err(PhasedFailure::Report(failed)) => inspect_phases(failed.work(), failed.finalization()),
      Err(PhasedFailure::Coordinator(error)) => handle_coordinator(error),
  }
  ```

  `PhasedReport::is_success` is removed: success values and failed reports have
  distinct types. `PhaseOutcome::result`, `interruption_after_return` and
  `destruction_panic` are replaced by complete classification and failed evidence:

  ```rust,ignore
  // Before: returned Ok could coexist with interruption or destruction failure.
  let returned = scope.work().result();
  let interrupted = scope.work().interruption_after_return();
  let destruction = scope.work().destruction_panic();
  // After: Ok proves the complete phase succeeded.
  match scope.work().classify() {
      Ok(value) => record_accepted(value),
      Err(failure) => record_failed(
          failure.returned_result(), // May retain an unaccepted returned value.
          failure.interruption_after_return(),
          failure.destruction_panic(),
      ),
  }
  ```

  No deprecated report or getter shims: interchangeable reports restore forged
  failure evidence, and raw success-shaped access on the canonical outcome
  restores omission of interruption/destruction. Same-name wait signatures cannot
  be overloaded by return type. Every old item has a Migration rustdoc pointer.

- **Breaking:** generic `CleanupSlot::acquire` and root `cleanup::Acquired` move
  to `cleanup::low_level::{acquire_pair, Acquired}`. Generic callbacks retain the
  native acquisition-to-pair gap and are explicitly weaker. Supported native
  acquisition now uses `CleanupSlot::acquire_semaphore` and `bind_udp`, with fixed
  library cleanup and no application callbacks between native success,
  registration and completed-future destruction. SQLx keeps its existing `pool_in`.

  ```rust,ignore
  // Before: caller assembles a native permit/finalizer pair.
  use batter::cleanup::Acquired;
  slot.acquire(|| async move {
      let permit = semaphore.acquire_owned().await?;
      Ok::<_, tokio::sync::AcquireError>(Acquired::new((), move || async move {
          drop(permit); Ok(())
      }))
  }).await?;
  // After: the native permit never escapes library cleanup ownership.
  slot.acquire_semaphore(semaphore).await?;

  // Before: socket acquisition and finalizer pairing in caller async glue.
  let socket = slot.acquire(socket_pair_factory).await?;
  // After: fixed native bind/release policy; caller clones still retain ownership.
  let socket = slot.bind_udp(address).await?;

  // For intentionally caller-owned, unsupported acquisition protocols only:
  use batter::cleanup::low_level::{Acquired, acquire_pair};
  let handle = acquire_pair(slot, caller_pair_factory).await?;
  ```

  No deprecated method shim or root alias: they would restore the generic
  temporal obligation on the protected acquisition path or blur that boundary.
  Manual `register` remains for explicit application hooks and supported adapters.
  The finite-command example now records socket-reference release separately
  from its application completion hook, preserving independent failure scenarios.

- Represent fixture-run ownership with one private state (`batter-vrp6`, T01 in
  the implicit-state inventory). A run holds either its live driver or the
  retained completion result, never independent optional copies. Repeated
  observation, timeout/resume, cached task errors and consuming report extraction
  retain their public contracts. Offline Tokio-task regressions cover those
  transitions and waiter loss; database provisioning and cleanup are unchanged.

- Represent periodic component ownership with one private state (`batter-u4lj`,
  F19 in the implicit-state inventory). Initializing holds the startup capability
  and its absolute deadline; running holds the acknowledged capability. Consuming
  acknowledgement and exit replace the paired optional owners and their runtime
  assertions. Scheduling, stopping classes, retained evidence and public APIs are
  unchanged. The first-success regression now continues past the original
  initialization deadline before checking readiness and clean shutdown.

- **Breaking:** consume startup handoff ownership (`batter-r4ir`, F08 in the
  implicit-state inventory). `StartingSupervisor::wait(&mut self)` becomes
  `finish(self)` and `wait_with_output(&mut self)` becomes
  `finish_with_output(self)`. A second handoff call now fails to compile instead
  of panicking after a completed wait. Result types, typed output, deferred
  readiness and observer behavior are unchanged. Update both call shapes:

  ```rust,ignore
  // Before: unit output
  let mut starting = startup.start();
  let running = starting.wait().await?;
  // After
  let starting = startup.start();
  let running = starting.finish().await?;

  // Before: typed output
  let mut starting = startup.start();
  let (running, address) = starting.wait_with_output().await?;
  // After
  let starting = startup.start();
  let (running, address) = starting.finish_with_output().await?;
  ```

  For either method, move the owner into helpers instead of passing
  `&mut StartingSupervisor`. Clone any observer before calling `finish`.
  A finish future owns the pending handoff even before its first poll; dropping
  it requests drain. For cancellation and resumption, retain one pinned future:

  ```rust,ignore
  // Before: a timed-out borrowed wait left `starting` available.
  let running = match timeout(limit, starting.wait()).await {
      Ok(result) => result?,
      Err(_) => starting.wait().await?,
  };
  // After: a timed-out borrow leaves the same future available.
  let finish = starting.finish();
  tokio::pin!(finish);
  let running = match timeout(limit, &mut finish).await {
      Ok(result) => result?,
      Err(_) => finish.await?,
  };
  // Typed output uses the same pattern with `finish_with_output()` and
  // destructures the returned `(running, output)` pair.
  ```

  No deprecated borrowed shim is retained: it would restore the known-invalid
  repeated handoff. The ordinary Rust rule against polling a completed future
  still applies. See the [API surface check](docs/evidence/startup-handoff-2026-11-05.md).

- Add `Origin::public_https` (`batter-321j`), retaining an immutable public
  destination policy through clients and requests. Reject special-use literal
  IPs and filter the exact DNS dial candidates without a second lookup.
  Include globally reachable AS112/AMT special-purpose blocks; regressions
  cover excluded range endpoints, adjacent public addresses and zero dial
  attempts for wholly disallowed answers.
  Existing HTTPS and loopback constructors retain their behavior.

- **Breaking:** `batter_axum::HttpFailure` (also `batter::axum::HttpFailure`)
  gains the permanent, unconditional `Disabled` variant. A group gate first
  produces it, but the failure remains part of the HTTP contract even if the
  gate seam is withdrawn. Its defaults are 503, code `disabled`, and standard
  infrastructure message `The service is temporarily disabled`. The group's
  renderer may select another status. No `#[deprecated]` shim is provided:
  the old variant set cannot render this new state. The owner approved this
  hard cut without a shim (2026-11-05, `batter-jkw6.7`).

  Exhaustive match, before:

  ```rust
  match failure {
      HttpFailure::Unavailable => unavailable(),
      HttpFailure::Cancelled => cancelled(),
      HttpFailure::DeadlineExceeded => deadline(),
      HttpFailure::Overloaded => overloaded(),
      HttpFailure::Internal => internal(),
  }
  ```

  After, add the new state explicitly:

  ```rust
  match failure {
      HttpFailure::Unavailable => unavailable(),
      HttpFailure::Cancelled => cancelled(),
      HttpFailure::DeadlineExceeded => deadline(),
      HttpFailure::Overloaded => overloaded(),
      HttpFailure::Internal => internal(),
      HttpFailure::Disabled => disabled(),
  }
  ```

  Wildcard match, before (still compiles, but now conflates disablement):

  ```rust
  match failure {
      HttpFailure::Internal => internal(),
      _ => unavailable(),
  }
  ```

  After, choose the intended disablement response explicitly:

  ```rust
  match failure {
      HttpFailure::Internal => internal(),
      HttpFailure::Disabled => disabled(),
      _ => unavailable(),
  }
  ```

- Repair the outbound ownership panel findings (`batter-4p4a`): retain bounded
  address fallback inside the exchange future, with at most two TCP candidates
  and one shared setup budget; drop losing sockets before TLS/HTTP. Preserve
  the earlier `Accept: */*` default when callers omit `Accept`, while retaining
  their explicit values. Add real TLS buffered-request/error-read controls and
  late setup-completion coverage, and retain the assessment's remaining caller
  obligations. Public call shapes remain unchanged.

- Own each outbound HTTP exchange's TCP/TLS connection and low-level hyper
  HTTP/1 driver (`batter-u387`). Deadline/cancellation gates now cover the real
  request handoff and each transport write/flush, including below TLS, so a
  stalled exchange cannot resume a queued writer after stopping. No connection
  pool, reuse or silent resend remains; each call pays fresh setup. Before
  handoff, expiry/cancellation now returns `NotStarted`, including during TLS
  setup, while connection errors/timeouts return `NotDispatched` from owned
  phases. Available replies still win after handoff. Public signatures, enum
  variants and labels are unchanged; no hard cut or deprecation shim applies.

- Pin `Send` on every public `batter-core` future and on the canonical SQLx and
  Runlimit futures, so a change that stops one being spawnable fails to compile.
  Tests only; no public API change (`batter-m5g4`).

- Warn on missing documentation, `unwrap`, leftover `dbg!`/`todo!`, assertions without
  messages and suppressions without reasons in every workspace lint inheritor; stable
  suppressions are now reasoned `#[expect]`s. Previously undocumented public
  `batter-sqlx` verification fields and variants gain rustdoc. No public API change
  (`batter-kbyg`).

- Migrate OTLP and the reference provider to reqwest 0.13.5 with explicit ring
  TLS and bundled WebPKI roots. Keep HTTP/1.1 and disable response decompression
  and protocol retries regardless of consumer features (`batter-7oob`).

- Refresh compatible workspace dependencies and move the Axum adapter to
  tower-http 0.7.1. Upgrade at-rest encryption to AES-GCM 0.11.1, HKDF/HMAC 0.13.0
  and SHA-256 0.11.1, using getrandom 0.4.3 directly for system randomness.
  Public APIs and version-1 ciphertext bytes are preserved (`batter-8e8r`).
- Fix outbound refusal fixtures on macOS by retaining an established loopback
  connection's client-side port throughout the attempt. The example and fault
  tests keep their exact non-dispatch assertions (`batter-8e8r.1`).

- Send one outbound provider HTTP request with exhaustive transport evidence
  through the new experimental package `batter-outbound-http` (`batter-3s1a`;
  [ADR-015](docs/adr/015-outbound-transport-evidence.md);
  [ADR-010 assessment](docs/adr/010-agent-only-consumption.md#outbound-exchange-assessment-batter-3s1a)),
  also `batter::outbound_http` behind the facade's new opt-in `outbound-http` feature.
  `Client::new(Origin, ConnectTimeout)` builds the only client profile: no
  redirects, proxy environment variables ignored (tested for `HTTP_PROXY` with a
  loopback origin), an ALPN list of `http/1.1` only, no response decompression
  (tested for gzip; Brotli, zstd and deflate are not compiled here), no reuse of
  a connection idle for more than four seconds, and the package's own rustls
  configuration with the *ring* provider passed explicitly, TLS 1.3 and 1.2 only
  and the operating system's certificate verifier for an HTTPS origin;
  `http1_only()`, `retry::never()` and `referer(false)` are also set as defence
  in depth. An HTTPS client loads the host certificate store when it is built
  and fails with `ClientError::Build` when that store is empty; a loopback
  client trusts no roots and never reads it. `Origin::https` admits one HTTPS
  origin and refuses a host that `http::Uri` rejects, and `Origin::loopback`
  admits plain HTTP to a literal loopback address.
  `client.request(method, segments)` percent-encodes each segment, marks every
  value passed to `header` sensitive and refuses framing and hop-by-hop
  headers. `prepare()` reports the first construction problem as
  a value-free `PrepareError` before an exchange exists: `EmptySegment` and
  `DotSegment`, also for the part of a segment before a `;`, `ControlCharacter`
  for a tab, line feed or carriage return in a segment, `InvalidUri` for a URL
  that is not a valid `http::Uri`, such as an over-long one, `ReservedHeader`,
  `BodyAlreadySet`, `Json`, `ConnectMethod` and `Build`, which no known input
  reaches after the other refusals (defence in depth). The non-`Clone`
  `PreparedRequest` is consumed by `send(deadline, limit)` or, with the
  package's `operation` feature, `send_in(&OperationContext, limit)`, inside a
  Tokio runtime with its time driver. The exhaustive, `#[must_use]` `Exchange` is
  `NotStarted(NotStarted)` (never handed to the HTTP client; `reason()` returns
  a `StartRefusal`), `NotDispatched(NotDispatched)` (connection establishment
  failed, so no request bytes were written; `failure()` returns a
  `ConnectFailure`), `Unknown(UnknownReason)` (may have reached the peer, and no
  response head that the HTTP client accepted arrived) or `Responded` (the
  status, sensitive headers and a `Body` read under a `ResponseLimit` of 1 byte
  to 64 MiB, with the status kept when the body fails). `NotStarted` and
  `NotDispatched` are opaque, with no public constructor or `Clone`, so only the
  package produces the two outcomes for which `proves_unsent()` holds; `Unknown`
  stays constructible as the conservative value for a lost exchange. `label()`
  returns one of twelve stable, value-free labels. One timer at the caller's
  deadline minus `RESERVE` (50 ms) bounds the head and the body, apart from a
  macOS certificate check that blocks the poll (source-inspected), a send with
  less than `RESERVE + MINIMUM_ATTEMPT` (100 ms) left never starts, and deadline
  reasons come only from that timer; `RESERVE` is not a recording budget. No
  `Debug` or `Display` output includes a URL, query, header value or body, and
  the package adds no instrumentation of its own; the `log` and `tracing`
  events of reqwest, hyper-util and rustls-platform-verifier, and rustls's own
  when another crate enables its `logging` feature, can name the destination
  host, socket addresses and certificate names, and the application's logger
  filters them. `NotDispatched` rests on reqwest and hyper-util
  implementation behaviour. The fault tests ran against the versions this
  repository's lockfile resolves (reqwest 0.13.5, hyper 1.11.1, hyper-util
  0.1.20), and only on Linux; the manifest requires reqwest `^0.13.5` and does
  not constrain hyper or hyper-util, so keep those versions or re-run the tests
  after upgrading them. What a status or body means, replay, idempotency keys,
  Retry-After, dispatch fences and reconciliation stay with applications;
  HTTP/2, proxies, certificate pinning and operator-supplied destinations are
  unsupported. Without `operation` the package has no `batter-core` dependency.
  Selecting the package, directly or through the facade's `outbound-http` feature,
  compiles reqwest's `rustls-no-provider` feature, rustls with *ring* and the
  platform verifier into the consumer, and no aws-lc-rs; the
  package neither installs nor needs a process-default crypto provider. Crates
  that call `rustls::ClientConfig::builder()` without a provider need the
  application root to install one with `CryptoProvider::install_default` when
  the application's graph also compiles aws-lc-rs into rustls, and a plain
  `reqwest::Client::new()` needs one when the graph's reqwest 0.13 has only
  `rustls-no-provider` (neither its `rustls` nor its `native-tls` feature). The facade's new `outbound_exchange` example writes its
  dispatch fence in the work phase of `reserve_finalization` before `send_in`,
  settles it from the outcome in the finalization phase, and leaves it held when
  a parent cancellation lets no recording step run. Additive API only: no
  `Breaking:`, `Migration:` or shim applies.

- Construct an application-installed panic hook that never writes payloads
  (`batter-4q78`;
  [ADR-010 assessment](docs/adr/010-agent-only-consumption.md#redacting-panic-hook-assessment-batter-4q78)).
  `redacting_panic_hook()` (also `batter::redacting_panic_hook`) returns a
  `#[must_use]` `Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>` that every
  binary passes, unwrapped, to `std::panic::set_hook` as the first statement of
  `main`, before argument parsing, configuration and tracing initialization. Each
  panic writes one line, `a thread panicked at <file>:<line>:<column>; panic
  payload redacted`, to standard error through a duplicate of descriptor 2, in
  one write when it fits in 512 bytes and in several otherwise; the text is part
  of the contract, and a later change to it will be recorded here. The hook never
  reads, writes or forwards the payload, so neither a `panic!` message nor the
  `Debug` of an error passed to `unwrap` reaches that output, although std still
  formats both into the payload before any hook runs. It calls no previous or
  default hook, emits no tracing event, prints no thread name or backtrace, never
  takes the `Stderr` lock and writes nothing when the descriptor cannot be
  duplicated, and it returns normally, so unwinding, joins, Tokio `JoinError`s and
  status 101 for an uncaught panic are unchanged. Batter still never installs,
  takes or replaces the process hook, which a scan of every workspace library's
  production sources now checks. Every checked-in executable root that consumes
  Batter, among the workspace members' binaries, examples and benchmarks and the
  consumer sources built outside the workspace, installs the hook first, except
  the live-suite preflight, the consumer provisioning harness and the HTTP
  adapter's dispatch benchmark; native Runledger and Runlimit roots, which name no
  Batter crate, keep their own policy. The rustdoc of `Command::start_with_unix_signals`,
  `ScopedStartup::with_unix_signals`, `DeferredScopedStartup::with_unix_signals`
  and `service::start` points to it. Std still
  prints a payload itself in a child that `std::process::Command` forks, a wrapper
  that formats `PanicHookInfo` or calls the default hook prints it again, and
  Tokio's `JoinError` formatting still includes a string payload. A structured,
  payload-free panic record outside the hook is follow-up `batter-krpp`. Additive
  API only: no `Breaking:`, `Migration:` or shim applies.

- Raise every package's minimum Rust version from 1.94 to 1.98.1, the pinned
  toolchain (`batter-wis2`). Rust 1.98.1 fixes a 1.98.0 vtable miscompilation.
  Applications on an older compiler must upgrade; no public item changes. CI
  now verifies one toolchain, and the detached `batter-at-rest` gate uses 1.98.1.
- Run bounded blocking work through `Bulkhead::run_blocking` (`batter-0772`;
  [ADR-010 assessment](docs/adr/010-agent-only-consumption.md#bounded-blocking-work-assessment-batter-0772)).
  `run_blocking(context, admission, work)` admits under the caller's context
  and `Admission` policy exactly as `enter` does, checks the context again
  after a permit is granted, records one bulkhead decision, and moves the
  permit into the closure handed to Tokio's blocking pool in the same poll.
  The closure holds that capacity until it returns or unwinds, even when the
  caller is cancelled, reaches its deadline or is dropped, and releases it
  before the result is delivered; Batter never aborts it. The new exhaustive
  `admission::BlockingError` has no `From` conversions and separates four
  outcomes: `NotAdmitted` (refused before handoff; the closure was destroyed
  uncalled), `NotStarted` (Tokio destroyed the admitted closure unstarted while
  its runtime shut down, which Tokio does not guarantee to do), `Abandoned`
  (the wait ended; the closure may still be running and keeps its permit) and
  `Panicked` (the original payload, retained behind redacted formatting). The
  closure's value is returned unconverted, so a fallible closure keeps its
  concrete error inside `Ok(Err(error))`, and the closure runs under the
  caller's tracing dispatcher in a `batter.blocking_work` span. A value or
  panic payload whose wait ended before the closure finished is destroyed
  unobserved under that dispatcher, including when Tokio drops it on the
  blocking thread. Abandoned
  closures are not process-owned: drain, dependent cleanup and shutdown reports
  neither wait for nor report them. `Bulkhead::enter` keeps its signature and
  behaviour; its rustdoc now directs synchronous CPU work and blocking I/O to
  `run_blocking` and states that a permit moved into `spawn_blocking` by hand
  leaves the context check and join handling to the caller. Additive API only:
  no `Breaking:`, `Migration:` or shim applies.

- Let finite commands own Unix-signal cancellation and return their checked
  value by move (`batter-od4b`,
  [ADR-010 assessment](docs/adr/010-agent-only-consumption.md#finite-command-signal-and-owned-completion-assessment-batter-od4b)).
  `Command::start_with_unix_signals() -> io::Result<CommandOwner<T, E>>` is the
  executable-root start; `Command::start_without_signals() -> CommandOwner<T, E>`
  serves reusable helpers and in-process tests and installs nothing; work
  registers its resources on its own `CommandScope` rather than awaiting a second
  command, whose cleanup an interrupted outer command would leave unjoined.
  Both return the sole, `#[must_use]` `CommandOwner`, with `cancel` and a
  consuming `finish` that returns `CommandSuccess<T>` (`value`, `into_value`,
  `stage`, `cleanup`; private fields; formatting omits the value) exactly when
  `CommandReport::is_success` holds, and otherwise the existing
  `CommandFailure::Report`, with a completed value only by reference, or
  `CommandFailure::Coordinator`, including on runtime shutdown; it never panics.
  `T` and `E` need only `Send + 'static`, not `Clone` or `Sync`. SIGTERM then
  SIGINT are installed synchronously before the start returns, or not at all for
  an already-cancelled or expired context. The coordinator polls them before
  invoking the factory, every round after cancellation and before the deadline,
  and when work returns, outside Tokio's cooperative budget, so a coincident
  signal is a late interruption and not success. A signal cancels the command's own context and descendants, never the
  parent, as `CommandCause::Interrupted(Interruption::Cancelled)`. Listeners drop
  after work-future destruction and before cleanup on every path; later SIGTERM
  and SIGINT are consumed without effect because Tokio never restores the
  replaced disposition. Dropping the owner or an unfinished `finish` cancels
  work, cleanup continues, and the unclaimed report is destroyed under the
  coordinator's tracing dispatcher and span. `start` and `check_command` are
  unchanged for reports several observers share.

  ```rust,ignore
  // Before: hand-installed listeners and a value copied out of a shared report.
  let command = Command::new(context, cleanup, work).start();
  let mut terminate = signal(SignalKind::terminate())?;
  let mut interrupt = signal(SignalKind::interrupt())?;
  tokio::select! {
      _ = terminate.recv() => command.cancel(),
      _ = interrupt.recv() => command.cancel(),
      _ = command.observer().wait() => {}
  }
  let report = check_command(command.wait().await)?;
  let value = report.work.as_ref().expect("checked success").clone();

  // After: the command owns its signals and moves the checked value out.
  let value = Command::new(context, cleanup, work)
      .start_with_unix_signals()?
      .finish()
      .await?
      .into_value();
  ```

  The `finite_command` example's inert helper returns the unstarted command, its
  root alone calls `start_with_unix_signals()?` and moves the reply, which
  derives no `Clone`, out of `CommandSuccess`, and its new `--until-signal` mode
  waits after registration until Ctrl-C or `kill -TERM`, then exits 1 with
  successful cleanup. Its tests use `start_without_signals`, plus one real
  SIGINT/SIGTERM root test. The `owned_pool` root uses the signal-owning path and
  `?` instead of `expect`. Not a hard cut: no `Breaking:`, `Migration:` or shim
  applies; no public item, signature, variant or field changed.

- Drive one job handler in a test without a worker, queue or database
  (`batter-3upk`, closing gap 7 of the
  [whole-application baseline](https://github.com/bpcakes/batter/blob/1630fe8d3f9b51b75417396bbd97478d4167b806/docs/evidence/whole-app-baseline-2026-10-09/README.md);
  [ADR-010 assessment](docs/adr/010-agent-only-consumption.md#handler-test-facility-assessment-batter-3upk)).
  `batter_runledger::test_support::HandlerInvocation`, reachable as
  `batter::runledger::test_support` with the facade's `runledger-test-support`
  feature, declares a budget, a fresh job or a claimed job's context
  (`for_context`, which rejects a non-positive run number or attempt), an
  optional resume checkpoint and the progress a retried row retains
  (`with_progress`, refused where the row refuses it), and `execute`
  runs the value a catalog registers through the worker's own dispatch with a
  real `JobExecution`: services that own the invocation's exit signal, so
  `job_phases` derives and the end cancels derived contexts; one monotonic
  deadline the budget after the future is first polled, read by `deadline()`,
  progress writes and the timeout alike; and in-memory progress persistence
  with the queue row's merge rule. The handler future is destroyed before the
  invocation ends, on every exit and when the future itself is destroyed. The
  run's exhaustive `HandlerExit` is the handler's own result when observed
  strictly before the deadline, `TimedOut` otherwise, or `Panicked` with the
  message, beside `PersistedProgress` and the contained exit-hook panics. Panics
  are caught around dispatch as well as polling, and an opaque `panic_any`
  payload is retained rather than dropped; as in the worker, a destructor that
  panics while the drive destroys the handler future is not contained. No
  retry, continuation, dead-letter or lease behaviour is simulated. The
  adapter's `test-support` feature now also selects `serde_json` and `uuid`.
  The facade-only consumer's job tests and the reference worker's tests drive
  their handlers through it instead of hand-written execution services; the
  reference worker keeps two only as negative controls, for services without an
  exit claim and for an invocation that already ended.

- **Breaking:** add fixture pools for separately provisioned PostgreSQL logins
  (`batter-7r3.8`).
  `ConnectionPlan::declare(reserved)` returns a `PlanDeclaration`; each
  `pool(PlannedPool)` returns an opaque `PoolKey`, and `FixtureDatabase::pool` /
  `DatabaseFixture::pool` select by key, refusing keys from another plan.
  `PlannedPool::lease_login` keeps the lease URL's login;
  `PlannedPool::password_login(options, username, password: SecretString)`
  replaces only the username and password of the acquired lease's native connect
  options, so no declaration can select another server or database or reuse the
  owner's password. `LeaseDatabaseMismatch` is the redacted cause, inside
  `sqlx::Error::Configuration`, when a lease URL selects a database other than
  the lease. Role provisioning, grants and `DROP ROLE` stay caller-owned.
  `ConnectionPlan::new` keeps its signature and lease-login behaviour.

  Changed (not a hard cut, so no `Migration:` rustdoc applies, and no public
  item, signature or variant changed; labelled `Breaking:` for the run-time
  failure below): every declared pool of a lease is
  now constructed and registered before the first connectivity check, so pools
  after a failed check, or after a cancelled owned acquisition waiter, exist and
  are closed before lease cleanup.
  This is observable only for eager pools (`min_connections > 0` with idle
  timeout and maximum lifetime disabled), which may connect as soon as they exist.
  The lease URL is parsed once per lease. A lease URL whose `dbname` query
  parameter selects another database, previously misrouted silently, now fails
  with `PoolAcquire`/`Connect` before any pool exists. `PoolAcquire`, `Connect`
  and `DatabaseCleanup::pool_failures` docs now say SQLx-typed rather than native,
  since that one cause is adapter-created. `ConnectionPlan` moved into a private
  submodule and is re-exported at the same path.

  ```text
  # Before: the pools connected to `other`, not to the lease's database.
  postgres://owner@db.example/lease_db?dbname=other
  # After: that lease URL fails with PoolAcquire/Connect before any pool
  # exists; a lease URL selects only the lease's own database.
  postgres://owner@db.example/lease_db
  ```

- **Breaking:** Remove all 17 public boolean-parameter wrappers introduced as
  deprecated compatibility paths in PR #67 (`batter-4dmd`). Settings selection,
  authority-policy builders and privilege construction now require the named
  methods below. No deprecated shim is retained: the explicit decision for this
  cut is to enforce the zero-boolean-parameter rule without exemptions, including
  on public APIs. This supersedes the one-release retention decision in PR #67.
  Internal APIs and fixture controls continue to use named choices.

  ```rust,ignore
  // Settings: before -> after
  source.select(allowed, reserved, false)?;
  source.select_dedicated(allowed)?;
  source.select(allowed, reserved, true)?;
  source.select_environment(allowed, reserved)?;

  // Authority builders: before -> after; false maps to Deny.
  spec.allow_grant_option(true);
  spec.grant_option(AuthorityAllowance::Allow);
  spec.allow_owner(true);
  spec.ownership(AuthorityAllowance::Allow);
  spec.allow_row_type_public_usage(true);
  spec.row_type_public_usage(AuthorityAllowance::Allow);
  routine.allow_security_definer(true);
  routine.security_definer(AuthorityAllowance::Allow);
  fragment.allow_schema_owner(true);
  fragment.schema_ownership(AuthorityAllowance::Allow);
  fragment.allow_relation_owner(true);
  fragment.relation_ownership(AuthorityAllowance::Allow);
  // Ownership safeguard: true maps to Deny; false maps to Allow.
  manifest.deny_current_database_ownership(true);
  manifest.database_ownership(AuthorityAllowance::Deny);

  AllowedPrivilege::new(privilege, false);
  AllowedPrivilege::privilege(privilege);
  AllowedPrivilege::new(privilege, true);
  AllowedPrivilege::grantable(privilege);
  ```

  `AuthorityAllowance` lives in `batter_sqlx::verification` and is also available
  through `batter::sqlx::verification`. The same method replacements apply to
  every declaration type that offered the old method. The verifier still owns
  validation and remote privilege inspection; named choices grant no remote proof.

- Add `PgLease::migrate_and_apply_with` (`batter-aouh`) for scoped application SQL
  after managed definitions and before the same transaction commits. Ownership
  and grants can publish with changed callers; managed definitions, ledger
  evidence, transaction continuity and revoked PUBLIC execution are rechecked.
  Refusals roll back the uncommitted apply and grants; already committed
  migrations and unconfirmed disposition remain distinct. The existing
  `migrate_and_apply` API and its no-application path are unchanged. See
  [ADR-013](docs/adr/013-managed-database-objects.md).

- Breaking: browser cookies are presented only where the route group's
  browser policy accepts ambient credentials (`batter-52s3`,
  [ADR-010 assessment](docs/adr/010-agent-only-consumption.md#browser-credential-gate-assessment-batter-52s3)).
  `batter_axum::browser::read_cookie` (also `batter::axum::browser::read_cookie`)
  is removed, and `BrowserPolicy::without_mutation_checks` takes a required
  `MutationCheckWaiver`. Every browser group now installs a gate, in the
  position its mutation check held, that records privately from the arrival
  method whether the request may present cookies; the new
  `browser::BrowserCredentials` extractor reads only that record. Safe methods
  are always granted; other methods are granted after `with_mutation_checks`
  passes or under `MutationCheckWaiver::ApplicationChecksMutations`, and refused
  under `MutationCheckWaiver::NoAmbientCredentials`. Requests outside a browser
  group, including a group or default group without a browser policy, a
  lower-level composition and a bare router, are refused on every method. A
  refusal is the typed `BrowserCredentialsRejection` (`UncheckedMutation` or
  `NoBrowserPolicy`), which renders as the sanitized 500 Problem JSON of
  `HttpFailure::Internal`. Responses, checks and headers of routes that read no
  cookie are unchanged.

  Reading a cookie in a handler:

  ```rust,ignore
  // Before
  async fn save(parts: Parts) -> Response {
      let session = read_cookie(&parts.headers, &name, CookieHeaderPolicy::TargetOnly)?;
      // ...
  }

  // After: the route sits in a group whose BrowserPolicy accepts credentials
  async fn save(credentials: BrowserCredentials) -> Response {
      let session = credentials.cookie(&name, CookieHeaderPolicy::TargetOnly)?;
      // ...
  }
  ```

  Choosing an unchecked browser group:

  ```rust,ignore
  // Before
  let reports = BrowserPolicy::without_mutation_checks(PrivateResponsePolicy::NoReferrer);

  // After: mutating routes that read no cookie
  let reports = BrowserPolicy::without_mutation_checks(
      PrivateResponsePolicy::NoReferrer,
      MutationCheckWaiver::NoAmbientCredentials,
  );
  ```

  A group whose mutations authenticate with a cookie should move to
  `BrowserPolicy::with_mutation_checks(.., MutationPolicy::exact_origin(..), ..)`;
  `MutationCheckWaiver::ApplicationChecksMutations` is for an application that
  verifies those requests itself, such as a cross-site form post checked against
  its own state value. A composition that owns the forgery check itself, or
  installs no route group, can read any header map with the deliberately
  unchecked `low_level::read_unchecked_cookie`, which has the old function's
  parser, results and errors.

  No one-release deprecated shim is kept for either change: a `read_cookie`
  alias or a one-argument `without_mutation_checks` would restore exactly the
  unchecked cookie session this change removes. The escape hatch has a new name
  so that the compiler's import suggestion cannot move a canonical consumer onto
  it silently. `BrowserCredentials::cookie`, `without_mutation_checks`,
  `read_unchecked_cookie` and the `browser` module carry `Migration:` notes, and
  compile-fail rustdocs reject the removed import, the one-argument form, and
  constructing or inserting `BrowserCredentials`. The public-API surface diff is
  [recorded](docs/evidence/browser-credentials-api-diff-2026-10-17/README.md).

- Update the locked `rustls` to 0.23.46 (`batter-ddc`). RUSTSEC-2026-0285,
  -0346, -0347, -0348 and -0349 affect 0.23.44, which the workspace reached
  through `sqlx-core`, `reqwest` and `bollard`; the update is lock-only and
  within every dependent's semver range. The
  [publication dossier](https://github.com/bpcakes/batter/blob/1630fe8d3f9b51b75417396bbd97478d4167b806/docs/evidence/publication-dossier-2026-10-17.md)
  records the remaining gates; nothing is published.
- **Breaking:** manage constraint triggers with the routines they bind
  (`batter-n2s1`,
  [ADR-013](docs/adr/013-managed-database-objects.md), amended 2026-10-16).
  `ManagedObject::constraint_trigger(table, name, source)` declares one
  `CREATE CONSTRAINT TRIGGER` statement (`OR REPLACE` is rejected, as
  PostgreSQL rejects it) and `Retirement::constraint_trigger(table, name)`
  retires one; both reuse the trigger identity `"name" ON "schema"."table"`, so
  a plain and a constraint trigger of one identity are a duplicate. PostgreSQL
  cannot replace a constraint trigger, so apply drops the trigger holding a
  pending entry's name and re-creates it from source in the apply transaction,
  after the routines it binds; a pending plain trigger whose name a constraint
  trigger holds is dropped first too, so a kind change converges without a
  retirement. A constraint trigger therefore never binds an earlier body
  between a migration's commit and apply's, and bootstraps with a new function
  on a fresh database. A changed, drifted or adopted constraint trigger holds
  `ACCESS EXCLUSIVE` on its table until commit; an unchanged set still executes
  no DDL. Because `DROP TRIGGER` removes either kind by name, every trigger drop,
  retirement or drop-before-create, first takes that `ACCESS EXCLUSIVE` lock with
  `LOCK TABLE ONLY` (on tables and partitioned tables), reads the trigger again
  and acts only on the kind it finds, so a trigger another session replaced with
  the other kind is never dropped by a retirement, and a partition clone that a
  retired parent's trigger took with it is simply not there. The apply
  transaction now runs at READ COMMITTED whatever the session default, which a
  REPEATABLE READ default would otherwise defeat; earlier releases ran it at the
  session default. A drop must also reach the relation apply read: when another
  session replaces a view or foreign table, which apply reads without
  `LOCK TABLE`, by a same-named table holding a constraint trigger, apply fails
  with `ManagedApplyError::IdentityMismatch` and rolls the drop back. Before any
  retirement or drop, apply takes every lock its trigger statements need on
  application tables: `ACCESS EXCLUSIVE` for drops and retirements and
  `SHARE ROW EXCLUSIVE` for other pending triggers, on each trigger's table and
  every partition of a partitioned table's tree, each with its own
  `LOCK TABLE ONLY`. It uses `NOWAIT` in a savepoint and, when a relation
  refuses, rolls back and waits for that relation alone. It never waits for one
  relation while holding another of the set, so neither a reader turning writer
  nor a write routed through a partitioned table can deadlock with it. Once it
  holds the set, it reads the partition trees again and takes a new set when a
  partition was attached or removed meanwhile. Foreign partitions cannot be
  locked on their own; a plain row trigger statement on their partitioned table
  locks them later, while holding the rest. A session `lock_timeout` bounds
  each wait. Apply gives up after 32 rounds, with the last refusal (`55P03`),
  or with `ManagedApplyError::Capacity`, whose rustdoc now covers this, when
  the trees still changed in the last round. After a trigger retirement,
  apply reads the catalog again. If another session replaced a managed
  trigger meanwhile, that read can add work outside the lock set, or a drop
  where the set holds only `SHARE ROW EXCLUSIVE`. Apply refuses such work
  with `ManagedApplyError::IdentityMismatch`, whose rustdoc now covers this,
  before requesting another lock, and the whole apply rolls back.

  Each lock needs `MAINTAIN`, `UPDATE`, `DELETE` or `TRUNCATE` on its relation,
  partitions included. Earlier releases needed only what the trigger
  statements need. An applying login that holds only `TRIGGER` on a table,
  which lets it create or replace plain triggers, now fails with `42501`
  before any change, as does one that owns a partitioned table but not all of
  its partitions. The owners must grant it `MAINTAIN`; Batter grants nothing.
  Every drop precedes the routine sources and trigger creates. Verification reports kind and checksum mismatches, drift (including
  deferrability, `WHEN` and a disabled trigger) and present retirements for the
  new kind with the existing findings. Ledger kind names, the ledger shape and
  the digests of existing kinds are unchanged; the new kind is recorded as
  `constraint_trigger`. `ManagedObjectError::SourceHeader` now describes either
  header form. The PostgreSQL lifecycle example adds a deferred constraint
  trigger. The Rust API change is additive apart from the enum variant in the
  next entry. The runtime changes above are not: the `READ COMMITTED` pin,
  and the lock privileges that existing deployments may need to grant first.
  Their migration guidance is above; no Rust shim applies to them.

  ```sql
  -- Before: enough for apply to create or replace a plain trigger.
  GRANT TRIGGER ON app_table TO applying_login;
  -- After: apply also locks each relation, partitions included, so the
  -- owner grants one of the lock privileges, for example:
  GRANT MAINTAIN ON app_table TO applying_login;
  ```

- Breaking: `batter_sqlx::managed::ManagedObjectKind` (also
  `batter::sqlx::managed::ManagedObjectKind`) gains `ConstraintTrigger`. Values
  of the new kind appear only for manifests that declare or retire a
  constraint trigger, but exhaustive matches no longer compile:

  ```rust,ignore
  // Before
  let label = match object.kind() {
      ManagedObjectKind::Function => "function",
      ManagedObjectKind::Procedure => "procedure",
      ManagedObjectKind::Trigger => "trigger",
  };
  // After
  let label = match object.kind() {
      ManagedObjectKind::Function => "function",
      ManagedObjectKind::Procedure => "procedure",
      ManagedObjectKind::Trigger => "trigger",
      ManagedObjectKind::ConstraintTrigger => "constraint trigger",
  };
  ```

  No one-release deprecated shim is kept: no alias or function can make an old
  exhaustive match cover a new variant, and reporting constraint triggers as
  `Trigger` would misstate how apply replaces them. The enum stays exhaustive so
  consumers review every kind apply can execute; its rustdoc carries a
  `Migration:` note. No existing call shape changes.

  Behaviour change in the same entry: catalog resolution used to report a
  constraint trigger as a plain trigger, so `Retirement::trigger` dropped a
  constraint trigger holding its name (for example one a migration created),
  and verification reported `RetiredManagedObjectPresent` until it did. A
  retirement now drops only a live object of its own kind, so that manifest
  leaves the constraint trigger in place and reports nothing. Retire it as its
  kind (the set digest changes with the retirement's kind):

  ```rust,ignore
  // Before
  Retirement::trigger(QualifiedName::new("app", "records")?, Identifier::new("records_check")?)
  // After
  Retirement::constraint_trigger(QualifiedName::new("app", "records")?, Identifier::new("records_check")?)
  ```

  No shim: making `Retirement::trigger` drop either kind would let a stale
  retirement drop a constraint trigger that later took the name.

- Enforce managed manifests' 64 MiB source limit while consuming their object
  iterators, before consuming retirements. Clarify that interrupted apply may
  have committed even when it returns no result. Add live managed-verifier
  regressions for concurrent apply, late ledger creation and malformed,
  row-secured or inherited ledgers (`batter-54d0.1`). Match their canonical live
  inventory entries to the runner's bare-name parser. Rustdoc ties transaction
  and session-lock termination to server-session termination. Public call shapes
  and persisted ledger formats are unchanged. Add a lazy object-count boundary
  regression, correct the live-runner summary to 157 cases, and clarify the
  PostgreSQL lock-before-snapshot reference (`batter-54d0.2`). Align the
  `CommitUnconfirmed` variant's rustdoc with verification's current-state,
  server-session termination and replay limits (`batter-54d0.3`).

- Add `batter_sqlx::managed` (also `batter::sqlx::managed`, feature `sqlx`):
  managed routines and the triggers that bind them, kept as source edited in
  place instead of whole bodies restated in migrations
  ([ADR-013](docs/adr/013-managed-database-objects.md)).
  `ManagedObjectManifest::new(ledger, PublicExecute::Revoke, objects,
  retirements)?` validates without a connection: each
  `ManagedObject::{function, procedure, trigger}` is exactly one
  `CREATE OR REPLACE` statement naming its declared schema-qualified identity,
  `Retirement::{function, procedure, trigger}` drops an object explicitly,
  `PublicExecute` has no default, and `digest()` is a SHA-256 set digest for
  release evidence. `PgLease::migrate_and_apply(&migrator, &manifest)` is the
  only apply path: it runs the application's SQLx migrator and then one apply
  transaction on the same connection, re-executing only new, changed or drifted
  entries, so an unchanged set executes no DDL. `VerificationPlan::managed_objects`,
  `with_managed_objects` and `verification::verify_managed_objects` verify the ledger,
  set digest, live rendered definitions, retirements and `PUBLIC` `EXECUTE`
  read-only. `batter-sqlx` gains a direct `sha2` dependency already in the
  lockfile. The PostgreSQL lifecycle example now migrates, applies one routine
  and one trigger, and gates readiness on both ledgers. Additive apart from the
  enum variants in the next entry.

- Breaking: add managed-object outcomes to four intentionally exhaustive
  verification enums. `FindingKind` gains `MissingManagedObjectLedger`,
  `ManagedObjectLedgerShape`, `MissingManagedObject`,
  `UnexpectedManagedObject`, `ManagedObjectChecksumMismatch`,
  `ManagedObjectDrift`, `ManagedObjectSetDigest`,
  `RetiredManagedObjectPresent` and `ManagedObjectPublicExecute`;
  `SupportedSurface` gains `ManagedObjects`; `UnsupportedSurface` gains
  `UnprotectedManagedObjectLedger`; `PlanError` gains
  `ManagedObjectsAlreadySelected` and `ConflictingLedger`. A plan without a
  managed-object manifest never produces them, but exhaustive matches no longer
  compile:

  ```rust,ignore
  // Before
  match error {
      PlanError::AuthorityAlreadySelected => "authority",
      PlanError::MigrationAlreadySelected => "migration",
      PlanError::SchemaInspectionAlreadySelected => "schema",
      PlanError::ConflictingRelationKind => "relation kind",
  }
  // After
  match error {
      PlanError::AuthorityAlreadySelected => "authority",
      PlanError::MigrationAlreadySelected => "migration",
      PlanError::SchemaInspectionAlreadySelected => "schema",
      PlanError::ConflictingRelationKind => "relation kind",
      PlanError::ManagedObjectsAlreadySelected => "managed objects",
      PlanError::ConflictingLedger => "ledger",
  }
  ```

  A `FindingKind`, `SupportedSurface` or `UnsupportedSurface` match adds the
  listed variants the same way, or a wildcard arm where the caller treats every
  finding alike. No one-release deprecated shim is kept: no alias or function
  can make an old exhaustive match cover a new variant, and reporting these
  outcomes as migration-ledger variants would misstate what was checked. The
  enums stay exhaustive so consumers review new outcomes; each enum's rustdoc
  carries a `Migration:` note. No runtime behavior changes for existing plans.

- Wrap and unwrap the `batter-at-rest` data key in fixed zeroizing stack
  buffers: `Keyring::seal`, `open`, `rewrap_envelope` and `rewrap` no longer
  allocate a temporary heap buffer for the 32-byte data key's ciphertext or
  plaintext. Version-1 bytes, HKDF inputs, AAD, authentication and randomness
  behavior are unchanged, as are the public API and persisted format. The AAD
  and HKDF info buffers, key-ID copies and owned outputs still allocate.
  Latency moved within a few percent in one local measurement and is not a
  promised speedup.

- Index admitted-router dispatch in `batter-axum`: assembly indexes the
  declared patterns of routers admitted through `GuardedRouter::from_router`,
  so a request that no native route matches consults only the inspection copy
  of an admitted router whose declared pattern matches its path, instead of
  every admitted router's copy in turn. Which router serves, and which requests
  reach the fallbacks, is unchanged. Such a request now costs at most one
  inspection routing whatever the number of admitted routers; the index lookup
  itself still compares, one by one, the capture and wildcard prefixes that
  declared patterns place at the same position. Lookup and teardown use stack
  bounded by the 25-capture limit, not by a pattern's literal depth. No public
  signature changes.

- Add `batter_runlimit::maintenance` (also `batter::runlimit::maintenance`,
  feature `runlimit-postgres`). `maintenance::register_in(target, name, limiter,
  ExpiryMaintenance::new(interval, maximum_rows, startup, shutdown)?)` registers
  a native `PostgresLimiter` or `PostgresGcraLimiter`'s `cleanup_expired` as a
  periodic component and returns the `MaintainedLimiter` to serve through
  `Quota::new` or the HTTP assembly; it is the only constructor of that type.
  The row bound is a `NonZeroU32`, each run's budget is derived from the native
  acquisition and operation timeouts, and every maintenance failure is retained
  as a recoverable periodic failure. Native limiters used directly are the named
  unmaintained low-level form. Additive; no existing signature changes.

- Narrow `RunlimitOperation::FixedWindowExpiryCleanup`: native fixed-window
  cleanup now identifies expired rows by primary key instead of `ctid`, so the
  selection renders `DELETE` with `SELECT` on `capacity_shard`,
  `config_fingerprint`, `subject_key` and `window_expires_at` instead of
  relation-level `SELECT`. No Rust signature changes. Compatibility: an older
  replica's cleanup still reads `ctid`, so narrow a provisioned role only after
  every replica runs this version. Until then, exact-role verification against
  a role provisioned from the old fragment reports the relation-level `SELECT`
  as excess authority. If that verification gates readiness, temporarily add
  relation-level `SELECT` on `runlimit_fixed_windows` to the application's
  manifest with `DeclarationPurpose::AllowedOnly` (for example, through
  `GrantFragment::with_relations`). Keep that allowance while upgrading every
  replica, then narrow the role and remove the allowance. Perform the revocation
  and replacement grants together in one transaction so running replicas never
  observe missing column grants: `REVOKE SELECT ON TABLE ... runlimit_fixed_windows` also
  removes that table's column `SELECT` grants, so re-apply the newly rendered
  grant plan afterwards.

- Add `Startup::protected` (also `batter::startup::Startup::protected`): protected
  startup initializers are owned async closures whose future the library boxes,
  and their `Ok` value is typed output delivered with the running owner by the
  new `StartingSupervisor::wait_with_output`. A failed startup never yields
  output; output returned while drain, cancellation or deadline is observed is
  destroyed before cleanup. `startup::Initializer<E>` names the `Send` initializer
  bound in return types. `startup::ApplicationError` lets `?` combine unrelated
  errors in an initializer and keeps the boxed cause downcastable, and
  `InitializationError<ApplicationError>` implements `std::error::Error`, so
  anyhow-style roots need no adapter type. The HTTP example now returns its bound
  address from startup. This is not a hard cut: `Startup::scoped`, its
  `StartupFuture` closures, `ScopedStartup::start`,
  `DeferredScopedStartup::start` and `service::start` keep their generic
  parameter lists and, for existing closures, their return types;
  `StartingSupervisor` gains a defaulted third type parameter, and its `wait`
  remains for unit output. `service::start` accepts unit-output async
  initializers but not typed output.

- Breaking: backfill the `Quota::run` work-future bound added after 0.0.1
  (also `batter::runlimit::Quota::run`). Work futures must be `Send`; generic
  wrappers must add `+ Send` to their `Fut: Future<Output = Result<T, E>>` bound.
  In a generic wrapper's `where` clause:

  ```rust,ignore
  // Before:
  Fut: Future<Output = Result<T, E>>,
  // After:
  Fut: Future<Output = Result<T, E>> + Send,
  ```

  For a future that retains shared data across an await, migrate captures:

  ```rust,ignore
  // Before: an Rc capture made the work future non-Send.
  let shared = std::rc::Rc::new(String::from("record"));
  quota.run(&context, checks, move |_| async move {
      tokio::task::yield_now().await;
      Ok::<_, std::convert::Infallible>(shared.len())
  }).await;

  // After: Arc<String> is Send; owned Send data is another option.
  let shared = std::sync::Arc::new(String::from("record"));
  quota.run(&context, checks, move |_| async move {
      tokio::task::yield_now().await;
      Ok::<_, std::convert::Infallible>(shared.len())
  }).await;
  ```

  The factory closure itself has no `Send` bound. A synchronous factory can
  extract owned `Send` data from thread-local state before creating the future.
  No deprecated shim is retained: Rust cannot overload `run` by the future's
  `Send` bound, and restoring its old bound would require a non-`Send` erased
  work future, breaking the canonical handler/task composition. A separately
  named local runner would be a new API, not source compatibility for old calls.
- Native Runledger PostgreSQL fixtures delegate host-port selection and binding
  to Docker on IPv4 loopback, matching the fixture URL and avoiding all-interface
  binds that can collide with unrelated outbound host sockets on Docker Desktop.
  Failed starts await cleanup of their uniquely identified container and
  anonymous volumes, honoring explicit keep mode. Cleanup failure retains the
  startup diagnostic. Docker publication can still fail; no application
  database operation is retried.
- Re-export `PgScopeError` from `batter_runledger` (also `batter::runledger`),
  the error `PgIntentScope::application` returns, so a consumer that handles it
  needs no direct `batter-sqlx` import. A whole-application fresh-agent
  baseline, recorded under `docs/evidence/whole-app-baseline-2026-10-09`, first
  failed to build on that missing re-export and four `CorrelationId` versus
  `&CorrelationId` type mismatches. The baseline also informed documentation
  repairs: how to run bounded startup work inside the protected scope,
  that `run_atomic` is bounded by wrapping it in `context.run`, that definition
  sync precedes `register_in`, that the runtime `sqlx::query_as` function is not
  a `PgNativeQuery`, that `AdmittedRequest::correlation_id` returns a reference,
  and that a handler test ends its invocation explicitly.
- Backfill the operation-authority hard cut and add a supported-path choice
  table to the facade's rustdoc front page; see the `Breaking (backfilled note)`
  entry below and `docs/evidence/public-api-diff-2026-10-09`.
- Supervise recurring maintenance as registered periodic components.
  `periodic::register_periodic_in` takes a sealed `RegistrationTarget`, a
  validated `PeriodicPolicy` and a per-run factory, and returns a read-only
  `PeriodicReader`. Batter owns the serial schedule, the per-run deadline and
  cancellation lineage, startup acknowledgement, the stopping class and the
  bounded diagnostics; the application owns the operation. One component owns
  one directly polled serial future, so invocations never overlap and nothing
  is spawned per run. The first invocation is immediate and later ones follow a
  fixed interval with missed ticks skipped, so one overdue invocation may run
  immediately after an overrun without replaying a burst; the semantics are
  recorded against pinned Tokio 1.53.1 timers in `docs/references.md`.
  The library realigns even short intervals within Tokio's five-ms Skip
  tolerance; sub-millisecond timer precision is not promised.
  A run budget longer than the interval is valid.

  `PeriodicStartup::immediate` acknowledges that the loop is initialized;
  `PeriodicStartup::after_first_success(allowance)` acknowledges only after one
  run succeeds within a validated total allowance, whose expiry is a distinct
  retained `PeriodicInitializationExpired` initialization failure that
  initiates drain. `PeriodicShutdown` requires one of two library-owned
  classes: `StopAtDrain` destroys an active run on drain, while
  `SupportThroughDrain` keeps running while ordinary components, admitted
  finite work and descendants, or native settlement still need it — a joined
  ordinary panic or abort, and pending or uncooperative native settlement, are
  not stopped proofs, and an unreached boundary closes support at the existing
  forced-cancellation step.
  `PeriodicFailure` converts a propagated application error into its
  recoverable variant, so `?` keeps the schedule and only an explicit
  `PeriodicFailure::Fatal` initiates drain; a recoverable failure or an expired
  run deadline permits only the next scheduled invocation.

  **Source-compatibility hard cut.** `ShutdownReport` gains a public
  `periodic: Vec<PeriodicRecord>` field carrying bounded, redacted evidence
  retained independently of each runner, including the concrete terminal cause
  of an escalated run or an expired initialization allowance. Code that constructs or exhaustively
  destructures `ShutdownReport` must be updated; match it with `..`. The
  coordinator is the only constructor, and no existing field changes meaning.
  For initialization expiry, the terminal sample's invocation counts admitted
  runs before expiry (zero if none), rather than identifying a failed run.

  The facade `worker` example replaces its hand-written drain-aware interval
  loop with both stopping classes and asserts that pruning admits nothing after
  drain while lease renewal keeps supporting a finite batch that is still
  draining. Registration authorizes recurrence only: it establishes no remote
  rollback, idempotence, successful renewal, fencing or absence of a timed-out
  effect, and lease-loss, freshness and durable witness policy stay
  application- or native-owned. No durable scheduler, retry framework,
  lease protocol or native maintenance SQL is added; `HealthMonitor` and OTLP
  scheduling are unchanged.

- Add `batter_runledger::job_phases` (also `batter::runledger::job_phases`), the
  one bridge from a native `JobExecution` and an explicit final-state reserve to
  `OperationPhases`. Work ends at the worker's own absolute deadline minus the
  reserve; finalization keeps that deadline; `Duration::ZERO` selects no reserve.
  The native invocation's exit cancels both phases through its own exit hook,
  with no caller guard or forwarding task. Derivation returns a typed
  `JobPhasesRejection` (`Unsupported`, `Ended`, `Exhausted`, `Reserve`) before
  any application work, including for custom execution services that make no
  exit claim.
- Add `OperationContext::split_finalization`, the zero-reserve form of
  `reserve_finalization`. It returns the same sibling `OperationPhases`, with
  both phases ending at the context's deadline, and shares the one
  work-deadline computation. `reserve_finalization` still rejects
  `Duration::ZERO`; no existing call changes behavior.
- Batch session settings and verify idle pooled sessions at acquisition instead
  of resetting them a second time. Reset uses five policy
  SQL statements (ROLLBACK, DISCARD ALL, native SET ROLE, one array-bound `set_config`
  statement, one verification); ordinary idle acquisition uses one verification,
  plus one batched native assignment check when custom settings are declared.
  Native role switching preserves effective-role-only function EXECUTE grants.
  Both role and custom-parameter SET authority are rechecked. These are statement counts,
  not measured network round trips or latency. Large profiles retain fixed query
  width, and live controls cover idle role/schema/parameter revocation, acquisition
  cost and timeout units. PostgreSQL 18 is explicitly the minimum supported server
  for both profile constructors and all PostgreSQL integrations.
- Give probe responses a selected private-response policy.
  `HttpBoundary::with_probe_response_policy(PrivateResponsePolicy)` applies that
  policy to every probe response, including the method rejection that answers an
  unsupported method on a probe path before any renderer runs. A probe sits
  outside every route group, so a group's `BrowserPolicy` never reached it, and
  those `405` responses previously carried no `Cache-Control`,
  `Referrer-Policy` or `X-Content-Type-Options`. A private administrative
  surface had to keep a post-assembly `PrivateResponsePolicy` layer over a taken
  router; the boundary now installs the policy around the probe routers during
  assembly, so that surface keeps the sealed `AssembledHttp` through
  registration instead. This is the capability `batter-probe-response-policy-2wz4`
  required before sealing.

  The selection changes response headers only. Probe status, the readiness
  decision, the rejection's `Allow` header, correlation, the single observation
  and probes staying outside application admission are unchanged; it applies to
  empty-body and application-rendered probes alike, and header values are set
  rather than appended, so a renderer applying the same policy leaves them
  single-valued. It is opt-in and scoped to probes: a boundary without it keeps
  probe responses exactly as before, unmatched paths remain the guarded or
  rendered fallback's concern, and guarded routes keep their own group's policy.
  Selecting twice keeps the last policy.

- Breaking: seal HTTP assembly and move deliberately caller-ordered composition
  into `batter_axum::low_level` (also `batter::axum::low_level`).
  `AssembledHttp::into_router` is removed. Assembly now has exactly two
  outcomes: `register_in`/`register_with_connect_info_in` for protected
  serving, and the new consuming `AssembledHttp::in_process`, which returns an
  opaque cloneable `InProcessClient` with
  `request(&self, Request<Body>) -> Response`. The client keeps its router
  private: it has no router conversion or accessor, no `Deref`/`AsRef`, no
  public field, no route or layer method, no Tower `Service`/`MakeService`
  implementation and no serving conversion, so no layer or route can be added
  outside the observer and nothing can be handed to `axum::serve`. Each of
  those escapes, and each relocated helper name at the crate root, has its own
  compile-fail control rather than sharing a grouped one, including bound
  controls for `Into<Router>`, `AsRef<Router>` and `Deref` and a control over
  the private router field. It prepares
  the router once, with the same `Router::with_state(())` preparation pinned
  Axum 0.8.9 performs in `into_make_service` and
  `into_make_service_with_connect_info`, then clones that prepared router per
  request; make-service stays unexposed. A request is polled, and its future
  destroyed, inside the caller's task under the boundary's existing dispatch
  and observation ownership, with no detached spawn. An in-process response
  establishes response construction only, never serving, connections, peers,
  body streaming or detached descendants.

  Eleven public helpers move to `low_level` with no crate-root aliases:
  `observe_http`, `request_admission`, `request_scope`, `operational_http`,
  `operational_http_with_quota`, `readiness`, `liveness`,
  `dependency_readiness`, `register_http`, `register_http_in` and
  `register_http_with_connect_info_in`. Their behavior and caller-obligation
  documentation are unchanged. Everything else keeps its existing supported
  path, including `RequestPolicy`, `ResponseConstructionBudget`,
  `HttpObservationLevel`, `HttpFailure`, `RequestInterruptionResponder`,
  `ReadinessPolicy`, `ReadinessDecision`, `AdmittedRequest`,
  `AdmittedRequestRejection`, `CorrelationId`,
  `render_infrastructure_failure`, `readiness_status`,
  `default_readiness_level`, the `browser` transport primitives and
  `quota_observation`.

  This is a hard cut with no deprecated root aliases and no `into_router` shim,
  so an invalid API path cannot be restored as a rollback mechanism. Migrate as
  follows.

  Taking the router for in-process requests:

  ```rust
  // Before
  let app: axum::Router = boundary.assemble(guarded).await?.into_router();
  let response = app.clone().oneshot(request).await.unwrap();

  // After
  let client = boundary.assemble(guarded).await?.in_process();
  let response = client.request(request).await;
  ```

  Importing a raw middleware or registration helper:

  ```rust
  // Before
  use batter_axum::{observe_http, operational_http, request_admission, request_scope};
  use batter_axum::{dependency_readiness, liveness, readiness};
  use batter_axum::{register_http, register_http_in, register_http_with_connect_info_in};
  use batter_axum::operational_http_with_quota;

  // After
  use batter_axum::low_level::{
      dependency_readiness, liveness, observe_http, operational_http,
      operational_http_with_quota, readiness, register_http, register_http_in,
      register_http_with_connect_info_in, request_admission, request_scope,
  };
  ```

  Through the facade, `batter::axum::register_http_in` becomes
  `batter::axum::low_level::register_http_in`; the same move applies to every
  helper above.

  A direct-peer composition that registered a taken router keeps the peer
  choice fused to assembly:

  ```rust
  // Before
  let router = boundary.assemble(guarded).await?.into_router();
  batter_axum::register_http_with_connect_info_in(scope, "http", listener, router)?;

  // After
  boundary
      .assemble(guarded)
      .await?
      .register_with_connect_info_in(scope, "http", listener)?;
  ```

  Runlimit's protected assembly is the one production adapter composition that
  deliberately orders this middleware itself, because authenticated quota
  checking has to sit between admission and body extraction. It now reaches
  `operational_http_with_quota`, `request_admission` and
  `register_http_with_connect_info_in` through `low_level`; its public
  `PreparedHttp`/`TestClient` surface, native quotas and
  `quota_observation` are unchanged.

  A composition that wrapped a taken router with an outer
  `operational_http_with_quota` has no sealed equivalent: the boundary's own
  observer is outermost and allocates no quota record, so a boundary request
  carries no quota writer at all. Build such a composition entirely from
  `low_level`, as Runlimit's assembly does.

- Compose native Runledger and Runlimit grant requirements into one exact-role
  manifest. `batter::sqlx::verification::GrantFragment` carries only object
  declarations, and `FragmentObjectPolicy` carries the application's explicit
  schema, PUBLIC-delivery, row-type and ownership choices for the objects a
  fragment declares; the current-database declaration, discovery scope and
  defaults, role ceilings and the ownership guard stay on the manifest.
  `ExactRoleManifest::with_fragment` consumes the manifest, so a rejected
  fragment or a capacity overflow leaves no partial grant set, and overlapping or
  reordered selections reach the one existing compiler and renderer as one
  deterministic plan. `runledger_postgres::grants` and `batter_runlimit::grants`
  publish this source version's operation-to-object inventory through it, reached
  as `batter::runledger::grants` and `batter::runlimit::grants`. Selections name
  operations, never role names, and there is no administrator preset. The
  inventories are frozen in offline oracles beside pinned native migration
  identities, and PostgreSQL 18.6 cases provision non-owner, non-superuser logins
  from the fragments and run both the real native operations and the real
  forbidden operations under them. Adoption is grant-only: rendered statements
  cannot remove privileges a provisioned role already holds.

- Reach Runledger and Runlimit through one `batter` dependency. The facade's
  feature bridges now expose every native library package as the native package
  itself: `batter::runledger::native::{core, postgres, runtime}` under
  `runledger`, `batter::runledger::native::test_support` under the new
  `runledger-test-support`, `batter::runlimit::memory` under `runlimit-memory`,
  and `batter::runlimit::native_transport::{http, axum}` under the new
  `runlimit-native-http` and `runlimit-native-axum`. A consumer needs no direct
  native-package declaration and no `[patch]` section; facade and direct paths
  keep one type identity. The default feature set stays empty, each namespace is
  absent without its feature, and `runlimit-native-axum` selects the Axum crate
  its native layer needs but never `batter-axum` or `batter::runlimit::http`.
  Reachability moves no ownership: `batter::runledger::register_in` remains the
  protected registration path and `batter::runlimit::http` the protected
  quota-before-body assembly, while each native module documents the obligations
  its callers take on. `runledger-tui` is binary-only and has no namespace.
  `consumers/single_facade_consumer.rs` is the executed acceptance consumer, and
  the [single-dependency recipe](docs/reference-compatibility.md#single-dependency-recipe)
  documents the selection. Publication order is unchanged and nothing is
  published.

- Extract the admitted request through one typed extractor. Guarded handlers
  and route layers take `AdmittedRequest`, whose `context()`,
  `correlation_id()` and `interruption_responder()` return the request's
  `OperationContext`, the `CorrelationId` that its operational wrapper generated
  and the admission policy's `RequestInterruptionResponder`. Admission records
  it privately, and only inside `operational_http`, which `HttpBoundary` and
  Runlimit's protected assembly always install. The value has no public
  constructor and is not `Clone`, so applications can neither construct it nor
  insert it into request extensions, and inserting or replacing the raw
  extensions cannot change it. Extracting it where admission recorded nothing,
  such as a route added after assembly or `request_admission` without
  `operational_http` outside it, answers the new `AdmittedRequestRejection`: the
  fixed 500 Problem JSON of `HttpFailure::Internal`, instead of Axum's
  missing-extension text that names the type. Renderer metadata also drops the
  admission record, so a request redispatched from it is not admitted. The
  facade HTTP example and the reference service use the extractor. Migration:
  replace `Extension<OperationContext>`, `Extension<CorrelationId>` and
  `Extension<RequestInterruptionResponder>` handler arguments with one
  `AdmittedRequest`; admission still inserts the raw extensions, so existing
  handlers keep working.
- Isolate private observation ownership at every application renderer boundary.
  Probe, failure/interruption and browser rejection metadata retain public
  correlation and application extensions but exclude the quota writer, shared
  observation state and operational ownership marker. Redispatching cloned
  metadata through operational middleware creates an independent request rather
  than altering the original request's correlation or quota observations.
- Render probe bodies from the readiness decision. `HttpBoundary` adds
  `with_rendered_liveness(path, render)` and
  `with_rendered_readiness(path, readiness, render)`: the application renderer
  receives the request metadata, and for readiness one fresh
  `ReadinessDecision`, and returns the body and headers, for example
  OpenAPI-documented JSON. The boundary keeps the probe path, its placement
  outside admission and every probe-collision check. It then sets liveness to
  200 with the default INFO completion severity, and sets readiness to
  `readiness_status` and replaces the `ReadinessDecision` and
  `HttpObservationLevel` extensions with the decision and the policy's
  severity, so a renderer cannot report an unready process as ready or change
  how the probe's completion is logged. `ReadinessEvaluator::with_condition`
  and `ReadinessPolicy::with_condition` add application readiness conditions,
  named by a validated `ReadinessCondition`, whose synchronous checks run only
  while the dependency is ready and can only turn a ready decision into the new
  `ReadinessUnreadyReason::Condition(name)`, rendered 503 and WARN by default.
  Migration: exhaustive matches on `ReadinessUnreadyReason` must add a
  `Condition(_)` arm; `default_readiness_level` already maps it to WARN. Replace
  probe handlers mounted beside the boundary with the rendered probe methods,
  and an application readiness check inside such a handler with
  `with_condition`. Existing empty-body probes are unchanged.
- Admit routers built by another router builder, for example an OpenAPI router
  converted with `Router::from`, through
  `GuardedRouter::from_router(router, RouteInventory::new(patterns)?)`. The
  application declares the route patterns the router may serve. Assembly
  checks each declared pattern and rejects probe collisions through a
  library-owned inspection copy of the router that calls or polls no
  application handler, fallback or middleware service, returning the new
  `BoundaryAssemblyError::RouteInventoryMismatch` for a pattern the router does
  not serve. Declared patterns join the group overlap check, and the new
  `OverlappingRouteInventory` rejects declared routes that share a path with
  other routes of their own group. An admitted router is never merged into the
  native router: requests that no native route matches are offered to it at
  the native router's root fallback, ahead of the default group's fallbacks,
  and it serves only those it routes to a declared pattern, inside its group's
  policy, so undeclared routes and its own fallbacks never serve. Assembly
  prepares each admitted router once, so its layers are built once rather than
  per request. `GuardedRouter` moves into its own module without changing its
  public path. Existing compositions are unchanged.
- Move the reference service's HTTP surface onto `HttpBoundary`, with lifecycle
  admission and the request deadline before trusted peer metadata and bearer
  authentication, following the repository owner's 2026-09-28 decision. Its
  `http::register_in` and `http::in_process_client` are now async:
  `register_in` registers through `AssembledHttp::register_with_connect_info_in`
  and returns `HttpRegistrationError`, and `in_process_client` returns
  `Result<InProcessRequestClient, BoundaryAssemblyError>`. Requests to a
  draining or not-yet-ready process, including those without credentials, now
  receive the admission rejection (503 `service_unavailable`) instead of 401;
  unmatched paths receive the 404 fallback only after admission instead of
  outside it; authentication now runs within the request deadline.
- Add named `HttpBoundary` route groups. `with_group(RouteGroup::new(name,
  policy, routes))` gives a set of guarded routes its own `RequestPolicy`, for
  example a longer upload budget, and an optional `BrowserPolicy`. The boundary
  installs one fixed order per group: `PrivateResponsePolicy` headers outside the
  group's admission, so admission, deadline, method and mutation rejections
  receive them; `MutationPolicy` checks with an application renderer on every
  method except GET, HEAD, OPTIONS and TRACE inside admission; then application
  layers. `HttpBoundary::new` also accepts a `GroupPolicy` for the default
  group, and existing `HttpBoundary::new(RequestPolicy)` callers are unchanged.
  Only the default group may declare fallbacks. `with_group` rejects invalid or
  reused names, empty groups and named-group fallbacks, and assembly rejects
  probes or groups that can match one request path, even with different
  methods, confirming each shared path by native routing without polling
  application code. The adapter README carries migration notes for per-handler
  Origin/CSRF checks, hand-written private-response middleware and separately
  layered budgets.
- Bound canonical adapter futures. `PgLease::acquire`, the `PgQueryHandle`
  helpers and every `run_atomic*` runner allocate their operation once on first
  poll (24-376 bytes, previously up to 79 KB). `Quota::run` erases its native
  check and admitted work, and `AttemptRunner::run` its native admission (about
  1.1 KB, previously up to 28 KB). Quota-protected Axum handlers composing these
  adapters now compile at rustc's default recursion limit and run on the default
  test-thread stack without local limits, `RUST_MIN_STACK` or boxing.
  `Quota::run` now requires a `Send` work future. Size tests run unoptimized and
  optimized, and an external composed-handler consumer runs in facade checks.
- Add checked owned-process wait and shutdown methods that propagate unsuccessful
  reports and coordinator failures through `?` while retaining successful report
  evidence. Explicit raw-report methods coexist with unchanged legacy signatures.
- Migrate the runnable service, worker, quota, SQLx, and reference consumers to
  checked completion. Preserve body and shutdown failures together in the finite
  process example and add external `anyhow`/`BoxError` lifecycle controls.
- Add public `batter-core::service` protected completion and the shared
  `telemetry::metrics::catalog`. The facade exposes service completion and an
  opt-in `otlp` feature for the new public `batter-otlp` package. The adapter
  guards catalog keys and descriptions before a shared SDK `ManualReader`, exports serial bounded
  OTLP/HTTP snapshots, and retains typed collector outcomes. It rejects
  unsupported response media types, including empty-body responses.
- Add the unpublished reference service's opt-in `metrics-export` consumer.
  Its `runtime::run` returns a retained `ServiceCompletion`, and `runtime::start`
  returns a `ServiceOwner` with cloneable observers. Final export follows the
  retained service result and closes normally afterward; metrics diagnostics
  never change the service result or exit classification.
- Add `batter_axum::browser::PrivateResponsePolicy`, an exhaustive choice
  between `SameOriginReferrer` (the default) and `NoReferrer` for private
  responses. The policy is one Tower layer and also applies directly to a
  `HeaderMap`; `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`
  stay fixed and weaker referrer policies are unrepresentable. Every
  application, including the unchanged compatibility `private_response` and
  `apply_private_response_headers`, now keeps an existing all-`no-referrer`
  field instead of replacing it with `same-origin`, so an outer layer cannot
  weaken an inner `NoReferrer` choice. Rustdoc explains the `Referer` and
  `Origin` consequences for document navigations and HTML form mutations.

- Breaking: add `ReadinessUnreadyReason::Condition(ReadinessCondition)` to the
  intentionally exhaustive readiness-reason enum (backfilled migration note).
  Exhaustive matches must handle application-condition denials as well as
  lifecycle and dependency reasons:

  ```rust
  // Before
  match reason {
      ReadinessUnreadyReason::Starting => "starting",
      ReadinessUnreadyReason::Draining => "draining",
      ReadinessUnreadyReason::Stopped => "stopped",
      ReadinessUnreadyReason::Dependency(_) => "dependency",
  }
  // After
  match reason {
      ReadinessUnreadyReason::Starting => "starting",
      ReadinessUnreadyReason::Draining => "draining",
      ReadinessUnreadyReason::Stopped => "stopped",
      ReadinessUnreadyReason::Dependency(_) => "dependency",
      ReadinessUnreadyReason::Condition(_) => "condition",
  }
  ```

  No one-release deprecated shim is kept: a function or alias cannot make the
  old exhaustive match cover a new variant. Collapsing a condition into an old
  reason would misrepresent why readiness was denied. The enum remains
  exhaustive so consumers explicitly review their response policy; the default
  HTTP mapping is still 503 and WARN. This note changes no runtime behavior.

- Breaking: separate operation cancellation authority from contexts (backfilled
  note; cut landed 2026-09-22 in `9f04aeb`, task `batter-tc9w.1`).
  `OperationContext::new`, `OperationContext::at`, `OperationContext::under` and
  `OperationContext::cancel` are removed from the public API, as is
  `OperationAdmission::admit`, and `OperationPhases` no longer implements
  `Clone`. A context is now observation and execution capability only; the new
  `OperationOwner` holds cancellation authority for one root or derived child,
  `RootDeadline` names an explicitly independent deadline, and
  `OperationContext::child` now returns `Result<OperationOwner, ConfigurationError>`
  instead of `Result<OperationContext, ConfigurationError>`.
  `OperationAdmission::admit_root` admits a process-linked root and returns its
  owner. No `#[deprecated]` shim is kept for any removed item: a context that can
  cancel itself, or a root created without a visible owner, is the state this
  cut removed, and the core keeps compile-fail controls that reject each old
  constructor. `docs/usage.md` ("Operation ownership and migration") explains
  how to decide between a root and a child. Migrate as follows.

  Creating an independent root budget:

  ```rust
  // Before
  let context = OperationContext::new(Duration::from_secs(2))?;
  let context = OperationContext::at(deadline);

  // After
  let context = OperationOwner::new(Duration::from_secs(2))?.into_context();
  let context = OperationOwner::at(RootDeadline::at(deadline)).into_context();
  ```

  Keeping the ability to cancel:

  ```rust
  // Before
  let context = OperationContext::new(budget)?;
  let shared = context.clone();
  context.cancel();

  // After
  let owner = OperationOwner::new(budget)?;
  let shared = owner.context().clone();
  owner.cancel();
  ```

  Deriving a child that inherits deadline and cancellation:

  ```rust
  // Before
  let child = OperationContext::under(step_deadline, &parent_token);

  // After
  let child = parent_context.child(step_budget)?; // an OperationOwner
  let context = child.context();
  ```

  Updating an existing `child` call:

  ```rust
  // Before
  let child: OperationContext = parent.child(step_budget)?;
  let value = child.run("step", work).await?;

  // After
  let child: OperationContext = parent.child(step_budget)?.into_context();
  let value = child.run("step", work).await?;
  // Retain the returned owner and borrow owner.context() instead when explicit
  // cancellation authority is needed.
  ```

  No deprecated same-name shim is kept for `child`: Rust cannot overload a method
  by return type, and restoring the old return would hide the child's owner on
  the canonical derivation path. `into_context()` is the explicit transition to
  an execution handle without cancellation authority.

  Admitting a request-scoped root from the process lifecycle:

  ```rust
  // Before
  let context = admission.admit(deadline)?;

  // After
  let owner = admission.admit_root(RootDeadline::at(deadline))?;
  let context = owner.into_context();
  ```

  Sharing phases with tasks:

  ```rust
  // Before
  let phases = context.reserve_finalization(reserve)?;
  tokio::spawn(run(phases.clone()));

  // After
  let phases = context.reserve_finalization(reserve)?;
  tokio::spawn(run(phases.work().clone()));
  ```

- Record the public-API diff between the 0.0.1 release and the current head
  under `docs/evidence/public-api-diff-2026-10-09`. It confirms that the
  operation-authority cut and the sealed HTTP assembly are the only removed or
  renamed public items in the Batter packages since 0.0.1, and that the native
  Runledger and Runlimit packages removed none; the two Runledger dead-letter
  re-exports it lists moved modules and keep their public paths. Every public
  hard cut now follows the rule in `AGENTS.md`: a `Breaking:` entry with
  before/after code, the removed name in the replacement's rustdoc, and a
  recorded shim decision.

## 0.0.1 — 2026-09-22

- Prepare the first crates.io release of the eight Batter packages. All internal
  path dependencies carry registry versions, native Runledger is coordinated at
  0.13.0, and native Runlimit is coordinated at 0.4.0. The two executable
  example packages remain unpublished.

- Add optional PostgreSQL `AttemptRunner`: native pre-authentication admission,
  bounded credential verification, transaction-fenced final decisions and atomic
  attempt/application completion. Durable rejections preserve failure audit;
  stale claims cannot invoke application work. Native uncertainty is retained,
  with no automatic replay or traffic-quota refund.
- Add `batter-sqlx::run_atomic_in` to preserve acknowledged atomic outcomes under
  an existing operation deadline. No caller-owned completion retention is needed.
- Update the Runlimit adapter for native typed subjects, capacities, exhaustive
  denials and separate single/batch errors. Existing quota workflows keep their
  semantics; custom native type integrations require source migration. Add memory
  GCRA batch-error compatibility and explicit independent-consumer source patches.

- Refresh the landing documentation, package descriptions and hosted evidence
  after the owned PostgreSQL scope cutover (`batter-q1t`).
- Breaking: replace the Runledger resource-view bridge with consuming owned
  transactions. `batter-sqlx` provides XID continuity, savepoint recovery,
  cancellation retirement and explicit completion evidence without a Runledger
  dependency. Runledger builds domain operations on this foundation; the optional
  Batter integration reexports that owner and snapshot-authoritative verification.
  No view compatibility module remains. These unpublished feature branches use
  coordinated Git pins and a consumer-root foundation patch pending a separate
  publication decision; see `docs/reference-compatibility.md`.

- Add consuming `PgLease::migrate` to run application-selected native SQLx
  migrations without exposing replaceable connection identity. Preserve native
  migration errors behind redacted `SqlxFailure` and retire on interruption.
- Supersede the PR #19 borrowed-resource composition API. Native shutdown retains
  its owned signal and consuming,
  unforgeable settlement; reference retirement retains `CommitUnconfirmed`.
  Bound the reference query future's private layout without changing ownership.

- Make PostgreSQL lease disposition unambiguous: native work either uses the
  result-driven `with_connection` path or the consuming
  `with_retiring_connection` path. Both expose only an opaque `PgSession` and
  opaque transactions with executor-only access, preventing safe replacement of
  the physical connection before disposition. An unfinished transaction keeps
  session-owned completion state dirty, so dropping or forgetting it retires the
  connection even after an application `Ok`. Since the native executor can issue
  raw transaction-control SQL, pool return additionally requires a private proof
  created only after a same-connection normalization handshake ends in a
  successful `ROLLBACK`; open or failed raw transactions are synchronized to
  idle without warning on the ordinary already-idle path, while cleanup failure retires the
  connection without changing the application result. The reference submission
  path uses a typed phase state to retain an acknowledged commit result or
  rolled-back failure across later cleanup interruption; only interruption while
  transaction disposition is unknown is reported as uncertain.
  `OperationContext::run_resolved` applies that retained disposition before
  telemetry finalization, keeping the observed outcome aligned with the public
  submission result. The verifier's lease-owned query phase is boxed at its
  ownership boundary so both ordinary and `test-support` SQLx package test
  targets stay within rustc's default type-layout query depth. Add
  `RunledgerTransaction` for
  atomic application writes and direct enqueue through the upstream capability;
  the facade's `runledger` feature also exposes its required `sqlx` capability.
- Keep every guarded `HttpBoundary` fallback behind lifecycle admission while
  only opaque, validated literal `ProbePath` values can select routes outside
  it. Repeated probe paths across liveness and readiness declarations now return
  a sanitized configuration error before Axum can panic. `GuardedRouter` now
  retains route identities across route, merge and typed nesting, while opaque
  nested services cannot enter the protected path. Async assembly rejects any
  retained guarded route identity that can match a reserved probe path by
  querying a library-owned inert inventory; application handlers, fallbacks and
  middleware are never polled. Nested operational/quota wrappers now share one
  library-owned observation state, retaining quota facts on the sole outer
  completion event in either supported wrapper order. Distinct observer and
  operational markers preserve correlation when plain `observe_http` is
  outermost. Document and test the non-commutative boundary: correlation must
  remain outside admission, deadlines and `request_scope`.
- Enforce that facade-owned runnable examples import the public `batter` path.

- Soften public status language now that the library is in internal use: drop
  not-production-validated framing while keeping unpublished-package,
  evidence-scope, and API-limit facts.

- Add `batter_axum::browser` with validated HTTPS/loopback origins,
  duplicate-aware opaque named-cookie reads, fixed host-only/root-path cookie
  set and removal, exact Origin/custom-marker/Fetch Metadata/JSON mutation
  signals, sanitized application-mappable rejections, and private-response
  headers. Every custom-marker policy automatically requires exact same-origin
  Fetch Metadata; an accepted marker name alone is not treated as browser or
  preflight provenance. Authentication, authorization, CORS, CSRF-token design,
  session persistence/revocation, and application error envelopes remain
  outside the adapter.
- Replace Axum-owned `ReadinessReason::Dependency(HealthStatus)`, which could
  represent a healthy dependency failure, with foundation-owned exhaustive
  classifications. `HealthStatus` now projects explicitly to
  `DependencyReadiness`; `ReadinessEvaluator` combines that result with lifecycle
  observation into `ReadinessDecision::Ready` or
  `Unready(ReadinessUnreadyReason)`.
  Axum carries the valid decision in response extensions and maps only transport
  status/severity. Migrate `ReadinessPolicy::reason()` to `decision()` and update
  `with_level` callbacks to accept `ReadinessDecision`. Replace
  `ReadinessReason::Ready` with `ReadinessDecision::Ready`, `.status()` with
  `readiness_status(decision)`, and `.level()` with
  `default_readiness_level(decision)`. Response-extension lookups must request
  `ReadinessDecision` and call `.unready_reason()` for its optional payload. The
  old `ReadinessReason` name is absent from both `batter_axum` and
  `batter::readiness`, so a stale typed extension lookup cannot be revived by
  changing only its import and then silently return `None`. Match
  `batter::readiness::ReadinessUnreadyReason` only inside an unready decision.
  No invalid or ambiguously named compatibility variant is retained.
- Replace clone-wide `ShutdownHandle::mark_ready` with one-shot readiness
  ownership. `Supervisor::start` and `run_until` consume approval automatically;
  only explicitly exceptional `start_unapproved` and `run_until_unapproved`
  paths withhold it. They return non-cloneable `UnapprovedSupervisor` and
  `UnapprovedDriver` owners; consume `approve_readiness()` to choose the normal
  transition. The caller-owned form remains movable after polling without
  separating the approval capability. Canonical
  `Startup` performs the same transition after successful initialization, while
  `without_readiness_approval()` changes its successful handoff type so deferred
  policy cannot be mistaken for an approved driver. Standalone lifecycles can
  explicitly construct a paired `ReadinessApproval`. Repeated approval, approval
  through shutdown/status/admission projections, and approval after transition
  no longer compile.
  Migration: callers that intentionally withheld approval must replace ordinary
  `start`/`run_until` with the corresponding explicitly unapproved path.
  `ShutdownHandle::new` and `Default` are removed: use `new_unapproved` only for
  a deliberately permanent Starting lifecycle, or construct the handle together
  with its one-shot approval for standalone admission.
- Split root lifecycle authority from consumer projections. `ShutdownHandle`
  now requests shutdown and constructs purpose-qualified views:
  `LifecycleStatus` for readiness/status, `OperationAdmission` for creating a
  readiness-gated downward-cancelled `OperationContext`, and `ShutdownSignal`
  for drain/cancellation observation. `RequestPolicy` now requires
  `OperationAdmission`; `ReadinessPolicy` and the status-only Axum readiness
  handler require `LifecycleStatus`. Migrate `handle.readiness()`,
  `handle.wait_ready()`, `handle.is_draining()`, and `handle.draining()` to
  `handle.status().readiness()`, `handle.status().wait_ready()`,
  `handle.status().is_draining()`, and `handle.signal().draining()` respectively;
  pass `handle.operation_admission()` to request policy. Raw `operation_token()`
  has no direct replacement: transient work uses `OperationAdmission::admit`
  while Ready, component drain work observes `ShutdownSignal::cancelled()`, and
  cleanup uses an independent bounded context. Managed supervision receives
  private coordinator authority directly and can no longer recover it through a
  read-only signal.
- Replace provenance-dependent `ShutdownSignal::mark_started` with a linear
  component-start boundary. `Supervisor::register` and constrained
  `Registration::register` factories now receive a non-cloneable
  `ComponentStartup`; consume `acknowledge_started()` after actual initialization
  and retain its returned non-cloneable `RunningComponent` while running, then
  return its `stopped()` proof after work ends.
  `HealthMonitor::run` no longer acknowledges a registered component: prefer
  `HealthMonitor::register_in`, or explicitly acknowledge the factory's
  `ComponentStartup` and pass `running.signal()` to `run`, retaining the running
  capability for its final `stopped()` proof. Passing a clone from
  `startup.shutdown()` deliberately leaves readiness pending.
- Add an opt-in `RetryOptions` / `execute_with_options` boundary for per-attempt
  deadline caps and optional injected equal jitter. Attempt deadlines are
  recomputed after backoff, cannot exceed the input total/work context, and have
  a distinct non-exhaustive `RetryExecutionError` outcome. Legacy `execute`,
  `execute_with_jitter`, `RetryError`, `StopReason`, and `Interruption` remain
  source-compatible and keep their previous meanings. Options are consumed once
  and intentionally are not clonable, preventing accidental duplication of a
  stateful jitter stream across concurrent executions. The default sampler
  specialization implements `Default`, so `RetryOptions::default()` needs no
  sampler type annotation. Retry completion now reconciles cancellation of the
  public attempt scope before accepting a value or classifying an error, even
  when the factory cancels that scope and returns in the same poll. This applies
  consistently to the legacy and options entrypoints without changing their
  error-enum shapes or the meanings of existing variants. Composite attempt
  results are mapped at the operation-owned observation boundary so application
  errors remain WARN `failed`, cancellation remains INFO `cancelled`, and neither
  can be mislabeled as a successful attempt. An error returned in the same poll
  as terminal cancellation remains available as `last_error` without being
  classified or replayed.
- Hard-cut SQLx verification to compiled inputs. `AuthorityPolicyBuilder::build`
  now returns the only executable generic authority value, migration construction
  and mutation are fallible, and non-empty `VerificationPlan` constructors plus
  fallible cross-axis composition feed `verify`. This removes
  `VerificationPolicy`, `VerificationRequest`, `verify_request`, mutable executable
  policy fields, `CompiledExactRole::authority_policy`,
  `VerificationError::InvalidPolicy`, and
  `PolicyError::EmptyVerificationRequest`. Relation/sequence namespace conflicts,
  duplicate/contradictory declarations, capacities, and migration-ledger kind
  conflicts now fail during pure construction. Catalog-identity failures retain
  their typed `PolicyError` cause, and report coverage has canonical ordering.
  `MigrationPolicy` and `MigrationExpectation` fields are now private; use their
  fallible constructors, modifiers, and read-only accessors instead of struct
  literals or field access. Exhaustive matches must handle the new
  `PolicyError::{ConflictingRelationKind, InvalidObjectPrivilege,
  ContradictoryAuthorityPrivilege}` and
  `VerificationError::{CatalogIdentity, CatalogPolicyExpansion}` variants.
  Object-kind-invalid privileges now fail as `InvalidObjectPrivilege`, including
  invalid required privileges that previously surfaced as
  `ContradictoryRequiredPrivilege`; duplicate legacy PUBLIC privilege atoms with
  conflicting grant-option values now fail instead of being merged. Internal
  catalog-policy expansion now checks identities and appends normalized defaults
  during cooperative traversal instead of synchronously sorting and re-indexing
  the full generated policy in one executor poll.
- Replace the reference package's erased `ConfigMode`/`RootSettings` boundary
  with disjoint `ServingSettings` and `MaintenanceSettings`. Serving now follows
  the inert `runtime::prepare` to consuming `runtime::run` handoff, and the
  infallible router consumes `PreparedHttp`. Maintenance accepts only its
  database capability, ignores known serving-only environment values and has no
  serving conversion. Ambient `PG*` conflicts now fail as settings errors during
  preparation, before protected startup acquires resources.
- Replace blocking retained-panic inspection with `PanicPayload::try_inspect`;
  concurrent or recursive inspection now returns `PanicPayloadBusy`.
- Advance the root workspace's immutable Runledger source from Git revision
  `d57ec6be61e9f00ccce373b19ca356cafe98f206` to PR #15 revision
  `638ee3480f69962597147f5d7bd52822267560b7`, which supplies
  `PgTransactionExecutor` for the executor-only transaction bridge; no sibling
  development checkout is required. The frozen consumer-evidence workspace
  retains the historical revision it evaluated.
- Capture finite-command interruption at the final poll before future destruction.
  Distinguish native termination before initialization from process drain in
  managed reports, and correct the reference root's empty-registry description.
- Managed stop-control failures are published immediately, including later clock
  tightening while native settlement remains pending.
- The offline retirement CLI emits structured, redacted recovery facts and keeps
  the cancellation job ID, original refusal facts and cleanup disposition.
- Reference worker settings expose validated configuration rather than a native
  supervisor builder. The composition root prepares and transfers native work to
  managed registration; the configuration consumer test follows that ownership.
- Hard-cut the reference runtime startup error to
  `ProtectedRuntimeStartupFailure`, removing `RuntimeStartupFailure` rather than
  retaining a deprecated alias. Add `RuntimePoolCleanupFailure` with typed report
  access when an otherwise successful shutdown omits the required
  `postgres.pool` cleanup record.
- PostgreSQL lifecycle pool construction is now lazy and registers close ownership
  before return. Connectivity failures therefore identify the explicit
  `postgres.probe` stage rather than the former eager acquisition step.
- Reference process controls retain simultaneous assertion and shutdown errors,
  and executable TERM/INT cases require a signal-specific acknowledgement from a
  dedicated test binary plus the separate production binary's unchanged
  empty-stdout/fixed-stderr exit contract. The production entrypoint has no test
  signal mode, and the package explicitly retains that entrypoint as Cargo's
  default run target.

- Native runtime integration now accepts `PreparedSupervisor`, an owned validated
  launch value, instead of an arbitrary application closure. Registration rejection
  and dropping an unstarted process cannot start native work. Native preparation
  errors remain part of owned application startup and retain its cleanup report.

- Add `command::Command` for finite callbacks with independently owned LIFO
  finalization, concrete work results, retained panic/cleanup outcomes and optional
  absolute total reservation. Command cancellation stays below the parent and
  cannot cancel cleanup. Migrate the UDP finite-command example to this owner.
- Add adapter-facing managed component registration with library-owned native
  initialization acknowledgement, independently retained settlement and cleanup
  eligibility. Preserve reports after wrapper abortion, including native/future
  failures. Anchor process shutdown phases to one first-stop timestamp. Native
  adapter accepts inert native preparation and the reference root keeps readiness
  unapproved until the delivery handler exists. Remove production startup-control
  jobs, leases, owner epochs and reconciliation pools; preserve applied migrations.
  Add explicit offline retirement with identity/quiescence checks, scoped native
  cancellation and retained ambiguous outcomes. Linux acceptance includes the
  production-root HTTP probe and retirement command on both supported toolchains.
- Add `batter::settings` for explicit bounded sources, integer/duration parsing
  and redacted diagnostics. HTTP and reference roots own their schemas and native
  constructors.
- Add the optional `batter-sqlx` PostgreSQL lease, probe and pool-close adapter,
  plus unpublished postgres-lifecycle and reference-service example packages.
  Isolated fixtures are opt-in under `batter-sqlx/test-support`; provisioning stays
  in the external harness.
- Add owned `startup::Startup`, `health::HealthMonitor`, and Axum operational
  helpers (`operational_http`, `ReadinessPolicy`, `register_http`).
- Retain operation, HTTP and process-task tracing parents when diagnostic INFO
  spans are filtered.
- Add component-ownership comparisons and HTTP/1.1 transport/lifetime suites on
  the shared Unix process harness.
- Add the `finite_command` example; finite work and service startup have distinct
  owned lifecycle entrypoints.
- Add `ShutdownCause::FiniteTaskExit` for shutdown initiated by admitted finite
  task failures. `ComponentExit` remains specific to registered critical
  components. Downstream exhaustive matches must add the new variant; code that
  handled finite failures under `ComponentExit` must handle `FiniteTaskExit`.
- Remove `ShutdownHandle::observer`; obtain completion observers through
  `RunningSupervisor::observer` after `Supervisor::start` so every observer has
  an owned completion publisher.
- Split the virtual workspace into `batter`, `batter-axum`, `batter-sqlx`,
  independent generic test support, and two unpublished example packages. HTTP
  imports move to `batter_axum`; the old `axum` and `postgres-example` features
  are removed. Keep PostgreSQL provisioning external and retain Rust 1.94 for
  every package.
- Expose `batter::telemetry::with_current_dispatch` for adapter futures while
  preserving dispatch during polling and destruction. Keep the combined HTTP
  `RequestPolicy` readiness/deadline contract unchanged.
- Adopt Jig with locked core/all-feature/doctest gates and example-only SQLx
  database tooling disabled. Keep the existing two-toolchain and HTTP checks.
- Move shared example support to `support.rs`, extract HTTP event assertions,
  and isolate cleanup log-capture tests without changing failure assertions.
- Exclude transient Jig backups from static package link inspection.
- Select the official Jig v0.3.0 release and document revision-preserving updates.
- Fix manual CI file-budget comparisons, cache the selected Jig runtime, and
  surface conflicting Markdown plan edits. Add CI/cache/merge/archive regressions.
- Retain Rust/ExecPlan tooling and one Jig policy workflow alongside the
  existing Rust matrix. Remove unused
  frontend/proxy settings, duplicate workflows, and the checkout helper.
- Include Jig's launcher and durable records in source archives while excluding
  local runtime/cache data and the deprecated adoption receipt.

- Enable workspace Clippy complexity/length limits of 20/100. Extract private
  cleanup/shutdown helpers while preserving behavior, including shutdown-future
  ownership through cleanup after component failure.

- Distinguish completed-but-unobserved tasks from abort targets, and arm emergency
  shutdown before a caller-owned driver is first polled.
- Preserve scoped tracing during future destruction as well as polling, including
  nested HTTP spans and task abort; no downstream wrapper is required.
- Report and log every skipped cleanup hook through one LIFO path, including
  the first hook skipped after budget exhaustion.
- Fix critical early-exit classification racing with drain; require explicit
  startup acknowledgements before publishing readiness.
- Add bounded finite process-owned tasks and a separately driven shutdown
  coordinator with repeatable, cancellation-safe completion observation.
- Add application-controlled HTTP infrastructure rendering and default-visible
  operation/HTTP/cleanup observations with sanitized fields and scoped tracing.
- Add explicit finalization reserves and caller-sampled deterministic-testable
  jitter, preserving total deadlines and provider lower bounds.
- Add process-owned and operation-budget examples and startup/drop/race,
  rendering/redaction, reserve/jitter regressions; extend local HTTP smoke to
  SIGINT, error envelopes, deadlines, and ordinary INFO telemetry.
- Upgrade all nine direct Rust dependencies to their latest stable releases and
  refresh Cargo.lock; see [exact versions](https://github.com/bpcakes/batter/blob/1630fe8d3f9b51b75417396bbd97478d4167b806/docs/references.md#dependency-refresh-2026-09-07).
- Pin the default Rust toolchain to 1.98.1. Raise the workspace minimum to 1.94
  for SQLx 0.9.0 and update the CI matrix to 1.94.0, 1.98.1, and stable.
- Normalize rustfmt output, remove a redundant cleanup-test closure, and escape
  a generic type in HTTP rustdoc. Failure-path assertions and runtime contracts
  remain unchanged.
- Optional adapter live cases have Linux
  evidence; the historical 58-entry reference inventory and separate maintenance
  probe passed on both supported toolchains. The current 64-entry inventory has
  five Linux-executed offline entries; its 59 database probes remain unexecuted.

## 0.1.0 — Initial source snapshot — 2026-09-07

Added critical-task lifecycle supervision, explicit phased shutdown/readiness,
LIFO asynchronous cleanup reports, deadline/cancellation contexts, opted-in
bounded retry policy, process-local concurrency admission, minimal tracing,
optional Axum middleware/probes, and a small test-support crate.

Added worker, HTTP, and native SQLx lifecycle examples; 67 authored failure-contract
tests; verification/packaging scripts; CI definition; architecture decisions;
Effect v4 design rationale; integration boundaries and a prioritized agent backlog.

Validation limitation: no Rust toolchain or dependency resolution was available
in the authoring environment. Compilation, tests, formatting, lints, documentation
builds, live examples, and MSRV compatibility remain unverified. Packages remained unpublished.
