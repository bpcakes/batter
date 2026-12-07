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
/// The calling crate needs a direct `sqlx` dependency with the `macros`
/// feature and any SQLx type features the query uses (for example, `json`).
/// Using `sqlx.toml` requires `sqlx/sqlx-toml`, including for type overrides
/// and custom database URL variables.
///
/// SQLx checks each query when Cargo expands the macro, using the description
/// from its build connection or offline metadata. Consumers select the
/// targets, features, and profiles that contain their queries and keep the
/// metadata used by each package (including dependencies) current. Live
/// descriptions must come from the intended server and database. For
/// unqualified names, use the same effective role and ordered `search_path`
/// as the decision pool.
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
/// The calling crate needs `sqlx/macros` and the query's SQLx type features.
/// See [`crate::decision_query_execute!`] for SQLx configuration, schema
/// inputs, and supported text and array bind types.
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
