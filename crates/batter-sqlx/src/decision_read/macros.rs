mod expand;

/// Checks inline SQL or `file = "./query.sql"` for an execute-only [`crate::PgDecisionQuery`].
/// Enable `sqlx/macros`, the query's SQLx type features, and `sqlx/sqlx-toml` if using `sqlx.toml`.
/// Supply current offline metadata or a build connection matching the runtime database, role, and search path.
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

/// Checks a single-column query for fetching. SQL sources and build requirements match [`crate::decision_query_execute!`].
/// Use `crate::sqlx::Type` for output overrides from your own `sqlx` module.
/// See [`crate::PgDecisionQuery`] for parameter casts such as `account <> $1::citext`.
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
