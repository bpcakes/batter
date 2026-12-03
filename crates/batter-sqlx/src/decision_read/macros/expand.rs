//! Internal expansion helper for checked decision query macros.
//!
//! Binds each argument eagerly in left-to-right order through
//! [`crate::__decision_query::CheckedArgs::bind`] (so owned `serde_json::Value`
//! parameters are encoded and iteratively dismantled before subsequent argument
//! expressions evaluate) and retains only zero-sized type witnesses for the
//! uncalled `::sqlx::query*!` compile-time check closures. Chunked 16- and
//! 4-argument peeling arms keep macro recursion depth well below Rust's default
//! `recursion_limit = 128` for statements with hundreds of parameters.

/// Internal expansion helper for checked decision query macros.
#[doc(hidden)]
#[macro_export]
macro_rules! __decision_query_expand {
    (
        @start
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        rest = [],
    ) => {{
        let __args = $crate::__decision_query::CheckedArgs::new();
        $crate::__decision_query_expand!(
            @peel
            args = __args,
            mode = $mode,
            out = [$($out)*],
            src = [$($src)*],
            bound = [],
            rest = [],
        )
    }};

    (
        @start
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        rest = [$($rest:expr),+],
    ) => {{
        let mut __args = $crate::__decision_query::CheckedArgs::new();
        $crate::__decision_query_expand!(
            @peel
            args = __args,
            mode = $mode,
            out = [$($out)*],
            src = [$($src)*],
            bound = [],
            rest = [$($rest),+],
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [
            $e0:expr, $e1:expr, $e2:expr, $e3:expr,
            $e4:expr, $e5:expr, $e6:expr, $e7:expr,
            $e8:expr, $e9:expr, $e10:expr, $e11:expr,
            $e12:expr, $e13:expr, $e14:expr, $e15:expr
            $(, $tail:expr)*
        ],
    ) => {
        match $args.bind($e0) { w0 =>
        match $args.bind($e1) { w1 =>
        match $args.bind($e2) { w2 =>
        match $args.bind($e3) { w3 =>
        match $args.bind($e4) { w4 =>
        match $args.bind($e5) { w5 =>
        match $args.bind($e6) { w6 =>
        match $args.bind($e7) { w7 =>
        match $args.bind($e8) { w8 =>
        match $args.bind($e9) { w9 =>
        match $args.bind($e10) { w10 =>
        match $args.bind($e11) { w11 =>
        match $args.bind($e12) { w12 =>
        match $args.bind($e13) { w13 =>
        match $args.bind($e14) { w14 =>
        match $args.bind($e15) { w15 =>
            $crate::__decision_query_expand!(
                @peel
                args = $args,
                mode = $mode,
                out = [$($out)*],
                src = [$($src)*],
                bound = [
                    $($bound)*
                    w0 w1 w2 w3 w4 w5 w6 w7 w8 w9 w10 w11 w12 w13 w14 w15
                ],
                rest = [$($tail),*],
            )
        }}}}}}}}}}}}}}}}
    };

    (
        @peel
        args = $args:ident,
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [$e0:expr, $e1:expr, $e2:expr, $e3:expr $(, $tail:expr)*],
    ) => {
        match $args.bind($e0) { w0 =>
        match $args.bind($e1) { w1 =>
        match $args.bind($e2) { w2 =>
        match $args.bind($e3) { w3 =>
            $crate::__decision_query_expand!(
                @peel
                args = $args,
                mode = $mode,
                out = [$($out)*],
                src = [$($src)*],
                bound = [$($bound)* w0 w1 w2 w3],
                rest = [$($tail),*],
            )
        }}}}
    };

    (
        @peel
        args = $args:ident,
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [$head:expr $(, $tail:expr)*],
    ) => {
        match $args.bind($head) {
            w => $crate::__decision_query_expand!(
                @peel
                args = $args,
                mode = $mode,
                out = [$($out)*],
                src = [$($src)*],
                bound = [$($bound)* w],
                rest = [$($tail),*],
            ),
        }
    };

    (
        @peel
        args = $args:ident,
        mode = execute,
        out = [],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::__decision_query::execute(
            || ::sqlx::query!(
                $sql $(+ $more)*
                $(, $crate::__decision_query::phantom($arg))*
            ),
            __sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = execute,
        out = [],
        src = [file ($path:literal)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            $path
        ));
        $crate::__decision_query::execute(
            || ::sqlx::query_file!(
                $path
                $(, $crate::__decision_query::phantom($arg))*
            ),
            __sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = scalar,
        out = [],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::__decision_query::scalar(
            || ::sqlx::query_scalar!(
                $sql $(+ $more)*
                $(, $crate::__decision_query::phantom($arg))*
            ),
            __sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = scalar,
        out = [],
        src = [file ($path:literal)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            $path
        ));
        $crate::__decision_query::scalar(
            || ::sqlx::query_file_scalar!(
                $path
                $(, $crate::__decision_query::phantom($arg))*
            ),
            __sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = row,
        out = [[$($lead:tt)*] [$($seg:ident)::+] { $($field:ident),+ }],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::__decision_query::record_witness(|| ::sqlx::query!(
            $sql $(+ $more)*
            $(, $crate::__decision_query::phantom($arg))*
        ))
        .check_fields(|__row| $($lead)* $($seg)::+ {
            $($field: __row.$field),*
        });
        $crate::__decision_query::row(
            || ::sqlx::query_as!(
                $($lead)* $($seg)::+,
                $sql $(+ $more)*
                $(, $crate::__decision_query::phantom($arg))*
            ),
            __sql,
            $args,
            |__row: $crate::__decision_query::PgRow|
                -> ::core::result::Result<$($lead)* $($seg)::+, $crate::__decision_query::SqlxError>
            {
                $crate::__decision_query::require_column_count(
                    &__row,
                    [$(::core::stringify!($field)),*].len(),
                )?;
                ::core::result::Result::Ok($($lead)* $($seg)::+ {
                    $($field: $crate::__decision_query::try_get_field(
                        &__row,
                        ::core::stringify!($field),
                    )?),*
                })
            },
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = row,
        out = [[$($lead:tt)*] [$($seg:ident)::+] { $($field:ident),+ }],
        src = [file ($path:literal)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            $path
        ));
        $crate::__decision_query::record_witness(|| ::sqlx::query_file!(
            $path
            $(, $crate::__decision_query::phantom($arg))*
        ))
        .check_fields(|__row| $($lead)* $($seg)::+ {
            $($field: __row.$field),*
        });
        $crate::__decision_query::row(
            || ::sqlx::query_file_as!(
                $($lead)* $($seg)::+,
                $path
                $(, $crate::__decision_query::phantom($arg))*
            ),
            __sql,
            $args,
            |__row: $crate::__decision_query::PgRow|
                -> ::core::result::Result<$($lead)* $($seg)::+, $crate::__decision_query::SqlxError>
            {
                $crate::__decision_query::require_column_count(
                    &__row,
                    [$(::core::stringify!($field)),*].len(),
                )?;
                ::core::result::Result::Ok($($lead)* $($seg)::+ {
                    $($field: $crate::__decision_query::try_get_field(
                        &__row,
                        ::core::stringify!($field),
                    )?),*
                })
            },
        )
    }};
}
