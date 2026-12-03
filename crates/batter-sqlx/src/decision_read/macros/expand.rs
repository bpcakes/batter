//! Internal expansion helper for checked decision query macros.
//!
//! Evaluates and encodes each argument in strict left-to-right `let`
//! statements via [`crate::low_level::__decision_query::CheckedArgs::bind`],
//! dropping every argument's temporaries (including `RefCell` borrows, mutex
//! guards, and iteratively dismantled owned `serde_json::Value`s) before the
//! next expression evaluates. Each binding uses a `@ _` identifier pattern so
//! caller-scope constants or unit structs can never collide as path patterns,
//! and retains only a `'static` zero-sized `ArgWitness` for the uncalled
//! `::sqlx::query*!` compile-time check closures. Chunked 16- and 4-argument
//! peeling arms keep macro recursion depth well below Rust's default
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
        let __batter_decision_query_args @ _ =
            $crate::low_level::__decision_query::CheckedArgs::new();
        $crate::__decision_query_expand!(
            @peel
            args = __batter_decision_query_args,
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
        let mut __batter_decision_query_args @ _ =
            $crate::low_level::__decision_query::CheckedArgs::new();
        $crate::__decision_query_expand!(
            @peel
            args = __batter_decision_query_args,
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
    ) => {{
        let __batter_decision_query_w0 @ _ = $args.bind($e0);
        let __batter_decision_query_w1 @ _ = $args.bind($e1);
        let __batter_decision_query_w2 @ _ = $args.bind($e2);
        let __batter_decision_query_w3 @ _ = $args.bind($e3);
        let __batter_decision_query_w4 @ _ = $args.bind($e4);
        let __batter_decision_query_w5 @ _ = $args.bind($e5);
        let __batter_decision_query_w6 @ _ = $args.bind($e6);
        let __batter_decision_query_w7 @ _ = $args.bind($e7);
        let __batter_decision_query_w8 @ _ = $args.bind($e8);
        let __batter_decision_query_w9 @ _ = $args.bind($e9);
        let __batter_decision_query_w10 @ _ = $args.bind($e10);
        let __batter_decision_query_w11 @ _ = $args.bind($e11);
        let __batter_decision_query_w12 @ _ = $args.bind($e12);
        let __batter_decision_query_w13 @ _ = $args.bind($e13);
        let __batter_decision_query_w14 @ _ = $args.bind($e14);
        let __batter_decision_query_w15 @ _ = $args.bind($e15);
        $crate::__decision_query_expand!(
            @peel
            args = $args,
            mode = $mode,
            out = [$($out)*],
            src = [$($src)*],
            bound = [
                $($bound)*
                __batter_decision_query_w0 __batter_decision_query_w1
                __batter_decision_query_w2 __batter_decision_query_w3
                __batter_decision_query_w4 __batter_decision_query_w5
                __batter_decision_query_w6 __batter_decision_query_w7
                __batter_decision_query_w8 __batter_decision_query_w9
                __batter_decision_query_w10 __batter_decision_query_w11
                __batter_decision_query_w12 __batter_decision_query_w13
                __batter_decision_query_w14 __batter_decision_query_w15
            ],
            rest = [$($tail),*],
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [$e0:expr, $e1:expr, $e2:expr, $e3:expr $(, $tail:expr)*],
    ) => {{
        let __batter_decision_query_w0 @ _ = $args.bind($e0);
        let __batter_decision_query_w1 @ _ = $args.bind($e1);
        let __batter_decision_query_w2 @ _ = $args.bind($e2);
        let __batter_decision_query_w3 @ _ = $args.bind($e3);
        $crate::__decision_query_expand!(
            @peel
            args = $args,
            mode = $mode,
            out = [$($out)*],
            src = [$($src)*],
            bound = [
                $($bound)*
                __batter_decision_query_w0 __batter_decision_query_w1
                __batter_decision_query_w2 __batter_decision_query_w3
            ],
            rest = [$($tail),*],
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [$head:expr $(, $tail:expr)*],
    ) => {{
        let __batter_decision_query_w @ _ = $args.bind($head);
        $crate::__decision_query_expand!(
            @peel
            args = $args,
            mode = $mode,
            out = [$($out)*],
            src = [$($src)*],
            bound = [$($bound)* __batter_decision_query_w],
            rest = [$($tail),*],
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = execute,
        out = [],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::low_level::__decision_query::execute(
            || ::sqlx::query!(
                $sql $(+ $more)*
                $(, $crate::low_level::__decision_query::phantom($arg))*
            ),
            __batter_sql,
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
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            $path
        ));
        $crate::low_level::__decision_query::execute(
            || ::sqlx::query_file!(
                $path
                $(, $crate::low_level::__decision_query::phantom($arg))*
            ),
            __batter_sql,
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
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::low_level::__decision_query::scalar(
            || ::sqlx::query_scalar!(
                $sql $(+ $more)*
                $(, $crate::low_level::__decision_query::phantom($arg))*
            ),
            __batter_sql,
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
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            $path
        ));
        $crate::low_level::__decision_query::scalar(
            || ::sqlx::query_file_scalar!(
                $path
                $(, $crate::low_level::__decision_query::phantom($arg))*
            ),
            __batter_sql,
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
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::low_level::__decision_query::record_witness(|| ::sqlx::query!(
            $sql $(+ $more)*
            $(, $crate::low_level::__decision_query::phantom($arg))*
        ))
        .check_fields(|__batter_row @ _| $($lead)* $($seg)::+ {
            $($field: __batter_row.$field),*
        });
        $crate::low_level::__decision_query::row(
            || ::sqlx::query_as!(
                $($lead)* $($seg)::+,
                $sql $(+ $more)*
                $(, $crate::low_level::__decision_query::phantom($arg))*
            ),
            __batter_sql,
            $args,
            |__batter_row @ _: $crate::low_level::__decision_query::PgRow|
                -> ::core::result::Result<
                    $($lead)* $($seg)::+,
                    $crate::low_level::__decision_query::SqlxError,
                >
            {
                $crate::low_level::__decision_query::require_column_count(
                    &__batter_row,
                    [$(::core::stringify!($field)),*].len(),
                )?;
                ::core::result::Result::Ok($($lead)* $($seg)::+ {
                    $($field: $crate::low_level::__decision_query::try_get_field(
                        &__batter_row,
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
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            $path
        ));
        $crate::low_level::__decision_query::record_witness(|| ::sqlx::query_file!(
            $path
            $(, $crate::low_level::__decision_query::phantom($arg))*
        ))
        .check_fields(|__batter_row @ _| $($lead)* $($seg)::+ {
            $($field: __batter_row.$field),*
        });
        $crate::low_level::__decision_query::row(
            || ::sqlx::query_file_as!(
                $($lead)* $($seg)::+,
                $path
                $(, $crate::low_level::__decision_query::phantom($arg))*
            ),
            __batter_sql,
            $args,
            |__batter_row @ _: $crate::low_level::__decision_query::PgRow|
                -> ::core::result::Result<
                    $($lead)* $($seg)::+,
                    $crate::low_level::__decision_query::SqlxError,
                >
            {
                $crate::low_level::__decision_query::require_column_count(
                    &__batter_row,
                    [$(::core::stringify!($field)),*].len(),
                )?;
                ::core::result::Result::Ok($($lead)* $($seg)::+ {
                    $($field: $crate::low_level::__decision_query::try_get_field(
                        &__batter_row,
                        ::core::stringify!($field),
                    )?),*
                })
            },
        )
    }};
}
