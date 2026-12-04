//! Compile-time-checked constructors for [`crate::PgDecisionQuery`].
//!
//! Each macro delegates SQL, parameter, and output checking to SQLx's native
//! compile-time macros (`sqlx::query!`, `sqlx::query_scalar!`,
//! `sqlx::query_as!`, and their `_file` counterparts) inside uncalled witness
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
/// metadata when `SQLX_OFFLINE=true` (or `DATABASE_URL` is unset), against a
/// live PostgreSQL database when online, and participates natively in
/// `cargo sqlx prepare` and `cargo sqlx prepare --check`.
///
/// Accepts either an inline string literal (or `+`-concatenated literals) or
/// `file = "relative/path.sql"` (relative to `CARGO_MANIFEST_DIR`), followed
/// by the exact bind expressions in `$1, $2, ...` order. Every argument is
/// evaluated once, left to right, immediately encoded via
/// [`crate::PgDecisionBind`] (static built-in OIDs, stack-safe iterative
/// `jsonb` encoding and disposal before later arguments evaluate, no catalog
/// type-name lookups), and checked against the Rust type SQLx assigns to PostgreSQL's
/// described parameter. Cast custom parameter types from built-in OIDs in SQL (for example
/// `$1::text::app_state`); SQLx's `as _` parameter override is not supported.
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
            out = [],
            src = [file ($path)],
            rest = [],
        )
    };
    (file = $path:literal, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            out = [],
            src = [file ($path)],
            rest = [$($arg),+],
        )
    };
    ($sql:literal $(+ $more:literal)* $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            out = [],
            src = [inline ($sql $(+ $more)*)],
            rest = [],
        )
    };
    ($sql:literal $(+ $more:literal)*, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = execute,
            out = [],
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
/// `batter-sqlx` keeps `macros`, `offline`, and `json` disabled. Verification
/// runs against committed `.sqlx/` offline metadata when `SQLX_OFFLINE=true`
/// (or `DATABASE_URL` is unset), against a live PostgreSQL database when
/// online, and participates natively in `cargo sqlx prepare` and
/// `cargo sqlx prepare --check`.
///
/// Accepts either an inline string literal (or `+`-concatenated literals) or
/// `file = "relative/path.sql"` (relative to `CARGO_MANIFEST_DIR`), followed
/// by the exact bind expressions in `$1, $2, ...` order. SQLx's column
/// nullability and type overrides (`"value!"`, `"value?"`, `"value!: T"`,
/// `"value!: _"`) work as in `sqlx::query_scalar!`. Every argument is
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
            out = [],
            src = [file ($path)],
            rest = [],
        )
    };
    (file = $path:literal, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            out = [],
            src = [file ($path)],
            rest = [$($arg),+],
        )
    };
    ($sql:literal $(+ $more:literal)* $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            out = [],
            src = [inline ($sql $(+ $more)*)],
            rest = [],
        )
    };
    ($sql:literal $(+ $more:literal)*, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = scalar,
            out = [],
            src = [inline ($sql $(+ $more)*)],
            rest = [$($arg),+],
        )
    };
}

/// Build a compile-time-checked multi-column [`crate::PgDecisionQuery`] mapping
/// each row into an explicit struct without requiring `#[derive(sqlx::FromRow)]`.
///
/// Requires `sqlx` with its `macros` feature (plus any optional SQLx type
/// features such as `json` used by the statement) in the **calling** crate;
/// `batter-sqlx` keeps `macros`, `offline`, and `json` disabled. Verification
/// runs against committed `.sqlx/` offline metadata when `SQLX_OFFLINE=true`
/// (or `DATABASE_URL` is unset), against a live PostgreSQL database when
/// online, and participates natively in `cargo sqlx prepare` and
/// `cargo sqlx prepare --check`.
///
/// Pass `OutStruct { field1, field2, ... }` followed by an inline string
/// literal (or `+`-concatenated literals) or `file = "relative/path.sql"`,
/// then the exact bind expressions in `$1, $2, ...` order. Compile-time checks
/// verify exact parameter count and types, exact column-to-field set equality
/// (no extra columns or missing fields), and exact Rust field types without
/// implicit `.into()` widening (for custom output types, name the concrete
/// type in the SQL column override, such as `AS "status!: MyStatus"`, rather
/// than the wildcard `AS "status!: _"`). Because SQLx's `query!` /
/// `query_file!` record witness derives [`std::fmt::Debug`] on its anonymous
/// record type, every field type must implement [`std::fmt::Debug`] (implement
/// a redacted `Debug` for sensitive domain types). Every argument is evaluated
/// once, left to right, immediately encoded via [`crate::PgDecisionBind`] with
/// its temporaries and source borrows released before subsequent arguments
/// evaluate. Cast shared Rust parameter types explicitly in operators and
/// routine calls, e.g. `account <> $1::citext` for case-insensitive inequality
/// and `$1::json` for legacy JSON. See [parameter types](crate::decision_query_execute!).
///
/// At runtime, [`crate::PgCheckedRow`] enforces exact column count, unique
/// column matching (allowing SQLx's `!`, `?`, and valid `: Type` override
/// suffixes and `r#` raw identifiers while rejecting malformed suffixes), and
/// `Type::compatible` even on `NULL`, while rejecting `.bind(...)` and
/// `execute` at compile time.
///
/// ```no_run
/// struct DecisionRow {
///     value: i64,
/// }
///
/// # async fn example(read: batter_sqlx::PgDecisionRead<'_>, id: i64)
/// # -> Result<DecisionRow, batter_sqlx::PgDecisionError> {
/// let query = batter_sqlx::decision_query_as!(
///     DecisionRow { value },
///     r#"SELECT $1::bigint AS "value!""#,
///     id,
/// );
/// read.fetch_one(query).await
/// # }
/// ```
///
/// A field type mismatch fails at compile time (including widening like `i32`
/// into `i64`):
///
/// ```compile_fail,E0308
/// struct WrongType {
///     value: String,
/// }
/// let _ = batter_sqlx::decision_query_as!(
///     WrongType { value },
///     r#"SELECT 42::bigint AS "value!""#,
/// );
/// ```
///
/// A zero-column statement is rejected at compile time:
///
/// ```compile_fail,E0308
/// struct Unused {
///     value: i64,
/// }
/// let _ = batter_sqlx::decision_query_as!(
///     Unused { value },
///     "DO $$ BEGIN NULL; END $$",
/// );
/// ```
///
/// Appending `.bind(...)` or passing to `execute` is rejected at compile time:
///
/// ```compile_fail,E0599
/// struct DecisionRow {
///     value: i64,
/// }
/// let _ = batter_sqlx::decision_query_as!(
///     DecisionRow { value },
///     r#"SELECT 42::bigint AS "value!""#,
/// )
/// .bind(1_i64);
/// ```
///
/// ```compile_fail,E0277
/// struct DecisionRow {
///     value: i64,
/// }
/// async fn cannot_execute(read: batter_sqlx::PgDecisionRead<'_>) {
///     let query = batter_sqlx::decision_query_as!(
///         DecisionRow { value },
///         r#"SELECT 42::bigint AS "value!""#,
///     );
///     let _ = read.execute(query).await;
/// }
/// ```
#[macro_export]
macro_rules! decision_query_as {
    (:: $($seg:ident)::+ { $($field:ident),+ $(,)? }, file = $path:literal $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[::] [$($seg)::+] { $($field),+ }],
            src = [file ($path)],
            rest = [],
        )
    };
    (:: $($seg:ident)::+ { $($field:ident),+ $(,)? }, file = $path:literal, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[::] [$($seg)::+] { $($field),+ }],
            src = [file ($path)],
            rest = [$($arg),+],
        )
    };
    (:: $($seg:ident)::+ { $($field:ident),+ $(,)? }, $sql:literal $(+ $more:literal)* $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[::] [$($seg)::+] { $($field),+ }],
            src = [inline ($sql $(+ $more)*)],
            rest = [],
        )
    };
    (:: $($seg:ident)::+ { $($field:ident),+ $(,)? }, $sql:literal $(+ $more:literal)*, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[::] [$($seg)::+] { $($field),+ }],
            src = [inline ($sql $(+ $more)*)],
            rest = [$($arg),+],
        )
    };
    ($($seg:ident)::+ { $($field:ident),+ $(,)? }, file = $path:literal $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[] [$($seg)::+] { $($field),+ }],
            src = [file ($path)],
            rest = [],
        )
    };
    ($($seg:ident)::+ { $($field:ident),+ $(,)? }, file = $path:literal, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[] [$($seg)::+] { $($field),+ }],
            src = [file ($path)],
            rest = [$($arg),+],
        )
    };
    ($($seg:ident)::+ { $($field:ident),+ $(,)? }, $sql:literal $(+ $more:literal)* $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[] [$($seg)::+] { $($field),+ }],
            src = [inline ($sql $(+ $more)*)],
            rest = [],
        )
    };
    ($($seg:ident)::+ { $($field:ident),+ $(,)? }, $sql:literal $(+ $more:literal)*, $($arg:expr),+ $(,)?) => {
        $crate::__decision_query_expand!(
            @start
            mode = row,
            out = [[] [$($seg)::+] { $($field),+ }],
            src = [inline ($sql $(+ $more)*)],
            rest = [$($arg),+],
        )
    };
}
