//! Compile-time-checked constructors for [`crate::PgDecisionQuery`].
//!
//! Each macro delegates SQL, parameter, and output checking to SQLx's native
//! compile-time macros (`sqlx::query!`, `sqlx::query_scalar!`,
//! and their `_file` counterparts) inside uncalled witness
//! closures, then builds a genuine [`crate::PgDecisionQuery`] whose parameters
//! are encoded strictly through [`crate::PgDecisionBind`].

mod expand;

/// Build a compile-time-checked [`crate::PgDecisionQuery`] for a statement
/// returning no non-`VOID` columns, accepted only by
/// [`crate::PgDecisionRead::execute`].
///
/// Requires `sqlx` with its `macros` feature (plus any optional SQLx type
/// features such as `json` used by the statement's parameters) in the
/// **calling** crate; `batter-sqlx` itself keeps `macros`, `offline`, and
/// `json` disabled. Verification runs against committed `.sqlx/` offline
/// metadata when `SQLX_OFFLINE=true` or the package's database URL is absent or
/// empty. Online checks use live PostgreSQL descriptions and participate in
/// `cargo sqlx prepare` and `cargo sqlx prepare --check`.
///
/// Start each offline and online check in a fresh Cargo build directory and
/// disable compiler caches such as sccache so every selected query expands.
/// SQLx 0.9.1 uses default-feature Cargo metadata to choose which workspace
/// packages to rebuild. A package that enables macros through an optional
/// feature can therefore reuse its offline build during an online check, even
/// when `--all-features` reaches Cargo.
///
/// Select the packages, targets, features, and Cargo profile used by the build
/// being verified. The example uses the shipping `release` profile. A development
/// check can skip queries behind `#[cfg(not(debug_assertions))]`. For a
/// package-local `.sqlx/`, run these commands from the package
/// directory, substituting your package name. Use the same explicit, absolute
/// `SQLX_OFFLINE_DIR` for offline verification and the shipped build. SQLx searches
/// that directory before the package and workspace caches, while `prepare --check`
/// compares live descriptions to `.sqlx/`. The example verifies that the shipping
/// directory is the prepared cache or a byte-identical copy. Export the selector
/// in both jobs even if development builds take it from `.env` or Cargo config.
/// During `prepare --check`, Cargo must allow the CLI to set `SQLX_OFFLINE=false`
/// and use its own temporary `SQLX_OFFLINE_DIR` for newly described queries.
///
/// Before the online check, export the URL of the intended database for the CLI
/// and for **each selected query package**. List their distinct variable names
/// in the loop below. The default is `DATABASE_URL`. For example, if a member's
/// `sqlx.toml` sets `common.database-url-var = "REPORTING_DATABASE_URL"`, use
/// `for url_var in DATABASE_URL REPORTING_DATABASE_URL`. A successful CLI
/// connection still allows a member with an absent or empty URL to use cached metadata.
/// SQLx prepares queries on its own connections. For unqualified names, configure
/// those connections with the effective role and ordered `search_path` that
/// [`crate::PgSessionProfile`] applies at execution. Prefer schema-qualified
/// references such as `SELECT worker.decide()`: two schemas in the same database
/// can define `decide()` with different return types.
///
/// ```sh
/// fresh_schema_check() (
///   schema_dir=$(mktemp -d) || exit 1
///   trap 'rm -rf "$schema_dir"' EXIT
///   export CARGO_TARGET_DIR="$schema_dir" CARGO_BUILD_BUILD_DIR="$schema_dir"
///   export RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER=
///   "$@"
/// )
/// for url_var in DATABASE_URL; do
///   if [ -z "$(printenv "$url_var")" ]; then
///     echo "Export $url_var for live schema verification" >&2
///     exit 1
///   fi
/// done
/// release_cache=$(CDPATH= cd -- "${SQLX_OFFLINE_DIR:-.sqlx}" && pwd -P) || exit 1
/// export SQLX_OFFLINE_DIR="$release_cache"
/// profile=release
/// diff -qr .sqlx "$SQLX_OFFLINE_DIR" &&
/// SQLX_OFFLINE=true fresh_schema_check \
///   cargo check --locked -p my_consumer --all-targets --all-features --profile "$profile" &&
/// fresh_schema_check \
///   cargo sqlx prepare --check -- --locked -p my_consumer --all-targets --all-features --profile "$profile"
/// ```
///
/// For a shared workspace cache, run from the workspace root. Replace
/// `-p my_consumer` with Cargo's `--workspace` in both commands and add SQLx's
/// `--workspace` before `--check` to select the root `.sqlx/`. The CLI passes
/// its connection URL to Cargo as `DATABASE_URL`, so members using that name
/// must target that database. Verify packages separately with package-local
/// caches if identical SQL needs different descriptions on different databases.
/// Run both checks for each distinct set of queries selected by your shipping
/// and test configurations, including custom profiles, feature combinations,
/// and target triples when they affect conditional compilation.
/// SQLx can warn about unused metadata and still succeed when a
/// target containing a query was skipped.
///
/// For incremental offline builds on stable Rust, track the metadata sources in
/// the consuming package's `build.rs`. This example uses a package-local
/// `.sqlx/` and an optional `SQLX_OFFLINE_DIR` set in Cargo's environment.
/// Use an absolute path for that variable in a workspace so Cargo and SQLx
/// resolve it identically. Track the workspace `.sqlx/` as well if queries
/// use that directory. Use paths relative to the consuming package for
/// `rerun-if-changed` directives that name workspace files.
///
/// ```no_run
/// println!("cargo::rerun-if-changed=.sqlx");
/// println!("cargo::rerun-if-env-changed=SQLX_OFFLINE_DIR");
/// if let Ok(dir) = std::env::var("SQLX_OFFLINE_DIR") {
///     println!("cargo::rerun-if-changed={dir}");
/// }
/// ```
///
/// Include directives only for metadata directories your project uses. If
/// SQLx loads the selector from a `.env` file, export the same value to Cargo
/// before each build, or track that file and each cache directory it can
/// select with `rerun-if-changed` in the consuming package.
/// If the package uses a `sqlx.toml` for type overrides, also add
/// `println!("cargo::rerun-if-changed=sqlx.toml");` for that file.
///
/// Accepts either an inline string literal (or `+`-concatenated literals) or
/// `file = "relative/path.sql"` (relative to `CARGO_MANIFEST_DIR`), followed
/// by the exact bind expressions in `$1, $2, ...` order. For a SQL file next
/// to `Cargo.toml`, include the directory component, e.g. `file = "./claim.sql"`.
/// Give an empty array bind its element type, e.g. `&[] as &[i64]` for `bigint[]`.
/// Every argument is evaluated once, left to right, immediately encoded via
/// [`crate::PgDecisionBind`] (static built-in OIDs, stack-safe iterative
/// `jsonb` encoding and disposal before later arguments evaluate, no catalog
/// type-name lookups), and checked against the Rust type SQLx assigns to PostgreSQL's
/// described parameter. Cast custom parameter types from built-in OIDs in SQL (for example
/// `$1::text::app_state`); SQLx's `as _` parameter override is not supported.
/// For scalar `TEXT` parameters, `String` and `&String` are checked as
/// `String`, including inside `Option`. Other text containers are checked as
/// `&str`. Choose a compatible SQLx input mapping when using type overrides.
/// Array binds support SQLx's default slice mappings and configured inputs
/// that preserve the Rust element type. For example, `&[&str]` binds to
/// `text[]` with its default `&[String]` mapping or `"TEXT[]" = "&[&str]"`
/// in `sqlx.toml`. `Vec<Option<i64>>` binds to `bigint[]` with its
/// default mapping or with `"INT8[]" = "Vec<Option<i64>>"` in `sqlx.toml`.
/// An owned mapping checks the element type including `Option`. A nullable
/// slice such as `&[Option<i64>]` binds with either the default `bigint[]`
/// mapping or `"INT8[]" = "&[Option<i64>]"`. `Vec<u8>`
/// likewise supports the default `bytea` input and `BYTEA = "Vec<u8>"`.
///
/// **Shared Rust parameter types:** SQLx maps some distinct PostgreSQL types
/// to the same Rust type (notably legacy `json` OID `114` and `jsonb` OID
/// `3802` both map to `serde_json::Value` under `sqlx/json`, and `citext`
/// shares `&str`/`String` with `text`). Because [`crate::PgDecisionBind`]
/// always sends a fixed built-in OID (`jsonb` `3802`, `text` `25`) in `Parse`,
/// cast parameters to the intended SQL type wherever it determines semantics.
/// This includes routine overloads and comparison operators. For example,
/// write `account <> $1::citext` for a case-insensitive decision. A bare text
/// parameter can select case-sensitive text inequality and reverse the result
/// for `ABC` and `abc`. Use `$1::json` for a routine that takes legacy JSON.
///
/// Returns `PgDecisionQuery<PgCheckedExecute>`, which rejects non-`VOID` rows
/// returned under runtime schema drift with [`crate::PgDecisionError::Statement`]
/// and rejects `.bind(...)`, `.map(...)`, `.try_map(...)`, and `fetch_*` calls
/// at compile time.
///
/// ```no_run
/// # async fn example(read: batter_sqlx::PgDecisionRead<'_>)
/// # -> Result<u64, batter_sqlx::PgDecisionError> {
/// let query = batter_sqlx::decision_query_execute!("DO $$ BEGIN NULL; END $$");
/// Ok(read.execute(query).await?.rows_affected())
/// # }
/// ```
///
/// A row-returning statement is rejected at compile time:
///
/// ```compile_fail,E0308
/// let _ = batter_sqlx::decision_query_execute!(r#"SELECT 42::bigint AS "value!""#);
/// ```
///
/// Passing an execute-only query to `fetch_one` is rejected at compile time:
///
/// ```compile_fail,E0277
/// async fn cannot_fetch(read: batter_sqlx::PgDecisionRead<'_>) {
///     let query = batter_sqlx::decision_query_execute!("DO $$ BEGIN NULL; END $$");
///     let _ = read.fetch_one(query).await;
/// }
/// ```
///
/// Appending extra `.bind(...)` calls after checking is rejected:
///
/// ```compile_fail,E0599
/// let _ = batter_sqlx::decision_query_execute!("DO $$ BEGIN NULL; END $$").bind(1_i64);
/// ```
#[macro_export]
macro_rules! decision_query_execute {
    (file = $path:literal $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            src = [file ($path)],
            rest = [],
        )
    };
    (file = $path:literal, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            src = [file ($path)],
            rest = [$($arg),+],
        )
    };
    ($sql:literal $(+ $more:literal)* $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            src = [inline ($sql $(+ $more)*)],
            rest = [],
        )
    };
    ($sql:literal $(+ $more:literal)*, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            src = [inline ($sql $(+ $more)*)],
            rest = [$($arg),+],
        )
    };
}

/// Build a compile-time-checked single-column scalar [`crate::PgDecisionQuery`]
/// for [`crate::PgDecisionRead::fetch_one`], `fetch_optional`, or `fetch_all`.
///
/// Requires `sqlx` with its `macros` feature (plus any optional SQLx type
/// features such as `json` used by the statement) in the **calling** crate;
/// `batter-sqlx` keeps `macros`, `offline`, and `json` disabled. See
/// [`crate::decision_query_execute!`] for verifying the shipped offline metadata
/// against each package's live database, selecting targets and features,
/// tracking incremental builds, and supported text and array mappings.
///
/// Accepts either an inline string literal (or `+`-concatenated literals) or
/// `file = "relative/path.sql"` (relative to `CARGO_MANIFEST_DIR`), followed
/// by the exact bind expressions in `$1, $2, ...` order. For a SQL file next
/// to `Cargo.toml`, use a path such as `file = "./decision.sql"`. Give an empty
/// array bind its element type, e.g. `&[] as &[i64]` for `bigint[]`. SQLx's column
/// nullability and type overrides (`"value!"`, `"value?"`, `"value!: T"`,
/// `"value!: _"`) use the native SQLx syntax. The macro reserves the relative
/// path `sqlx::` for native SQLx during type checking. For a type in your own
/// `sqlx` module, qualify it from the crate root, e.g.
/// `AS "value!: crate::sqlx::AccountId"`, or import `AccountId` into scope
/// and use `AS "value!: AccountId"`. Every argument is
/// evaluated once, left to right, immediately encoded via
/// [`crate::PgDecisionBind`] (static built-in OIDs, stack-safe iterative
/// `jsonb` encoding and disposal before later arguments evaluate, no catalog
/// type-name lookups), and checked against the Rust type SQLx assigns to PostgreSQL's
/// described parameter. When two SQL types share a Rust type, cast to the intended SQL type
/// in comparisons and routine calls. For example, `account <> $1::citext`
/// preserves case-insensitive inequality and `$1::json` selects legacy JSON.
/// See [shared Rust parameter types](crate::decision_query_execute!) for why.
///
/// Returns `PgDecisionQuery<PgCheckedScalar<T>>`, which preserves the same
/// runtime single-column arity, `Type::compatible` (including `NULL`), and
/// `MultipleRows` checks as [`crate::PgDecisionQuery::scalar`], while
/// rejecting `.bind(...)` and `execute` at compile time.
///
/// ```no_run
/// # async fn example(read: batter_sqlx::PgDecisionRead<'_>, id: i64)
/// # -> Result<i64, batter_sqlx::PgDecisionError> {
/// let query = batter_sqlx::decision_query_scalar!(r#"SELECT $1::bigint AS "value!""#, id);
/// read.fetch_one(query).await
/// # }
/// ```
///
/// Parameter type and count mismatches fail at compile time:
///
/// ```compile_fail,E0308
/// let _ = batter_sqlx::decision_query_scalar!(r#"SELECT $1::bigint AS "value!""#, "wrong");
/// ```
///
/// ```compile_fail
/// let _ = batter_sqlx::decision_query_scalar!(r#"SELECT $1::bigint AS "value!""#);
/// ```
///
/// Result type mismatches fail at compile time:
///
/// ```compile_fail,E0308
/// let _: batter_sqlx::PgDecisionQuery<batter_sqlx::PgCheckedScalar<bool>> =
///     batter_sqlx::decision_query_scalar!(r#"SELECT 42::bigint AS "value!""#);
/// ```
///
/// A zero-column statement is rejected at compile time:
///
/// ```compile_fail,E0308
/// let _ = batter_sqlx::decision_query_scalar!("DO $$ BEGIN NULL; END $$");
/// ```
///
/// Appending `.bind(...)` or passing to `execute` is rejected at compile time:
///
/// ```compile_fail,E0599
/// let _ = batter_sqlx::decision_query_scalar!(r#"SELECT 42::bigint AS "value!""#).bind(1_i64);
/// ```
///
/// ```compile_fail,E0277
/// async fn cannot_execute(read: batter_sqlx::PgDecisionRead<'_>) {
///     let query = batter_sqlx::decision_query_scalar!(r#"SELECT 42::bigint AS "value!""#);
///     let _ = read.execute(query).await;
/// }
/// ```
#[macro_export]
macro_rules! decision_query_scalar {
    (file = $path:literal $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            src = [file ($path)],
            rest = [],
        )
    };
    (file = $path:literal, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            src = [file ($path)],
            rest = [$($arg),+],
        )
    };
    ($sql:literal $(+ $more:literal)* $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            src = [inline ($sql $(+ $more)*)],
            rest = [],
        )
    };
    ($sql:literal $(+ $more:literal)*, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            src = [inline ($sql $(+ $more)*)],
            rest = [$($arg),+],
        )
    };
}
