// Separate statements drop bind temporaries before the next expression can borrow or move the same value.
#[doc(hidden)]
#[macro_export]
macro_rules! __decision_query_expand {
    (
        @start
        mode = $mode:ident,
        src = [$($src:tt)*],
        rest = [],
    ) => {{
        let __batter_decision_query_args @ _ =
            $crate::low_level::__decision_query::CheckedArgs::new();
        $crate::__decision_query_expand!(
            @peel
            args = __batter_decision_query_args,
            mode = $mode,
            src = [$($src)*],
            bound = [],
            rest = [],
        )
    }};

    (
        @start
        mode = $mode:ident,
        src = [$($src:tt)*],
        rest = [$($rest:expr),+],
    ) => {{
        let mut __batter_decision_query_args @ _ =
            $crate::low_level::__decision_query::CheckedArgs::new();
        $crate::__decision_query_expand!(
            @peel
            args = __batter_decision_query_args,
            mode = $mode,
            src = [$($src)*],
            bound = [],
            rest = [$($rest),+],
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = $mode:ident,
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
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [$head:expr $(, $tail:expr)*],
    ) => {{
        let __batter_decision_query_w @ _ = $args.bind($head);
        $crate::__decision_query_expand!(
            @peel
            args = $args,
            mode = $mode,
            src = [$($src)*],
            bound = [$($bound)* __batter_decision_query_w],
            rest = [$($tail),*],
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = execute,
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::low_level::__decision_query::execute(
            $crate::__decision_query_expand!(@witness query(
                $sql $(+ $more)*
                $(, $crate::low_level::__decision_query::phantom($arg))*
            )),
            __batter_sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = execute,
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
            $crate::__decision_query_expand!(@witness query_file(
                $path
                $(, $crate::low_level::__decision_query::phantom($arg))*
            )),
            __batter_sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = scalar,
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __batter_sql @ _: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::low_level::__decision_query::scalar(
            $crate::__decision_query_expand!(@witness query_scalar(
                $sql $(+ $more)*
                $(, $crate::low_level::__decision_query::phantom($arg))*
            )),
            __batter_sql,
            $args,
        )
    }};

    (
        @peel
        args = $args:ident,
        mode = scalar,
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
            $crate::__decision_query_expand!(@witness query_file_scalar(
                $path
                $(, $crate::low_level::__decision_query::phantom($arg))*
            )),
            __batter_sql,
            $args,
        )
    }};

    // SQLx emits relative sqlx::types paths even when the caller imports Batter's sqlx facade.
    (@witness $query:ident($($tokens:tt)*)) => {
        || {
            mod sqlx {
                pub(super) use ::sqlx::*;
                // Matching by value precedes SQLx's autoref fallback, which leaves Vec elements ambiguous for slice parameters.
                #[allow(dead_code)]
                pub(super) trait SliceParameter<'a, E: 'a>: Sized {
                    fn wrap_same(self) -> &'a [E] {
                        ::sqlx::ty_match::conjure_value()
                    }
                }
                impl<'a, E> SliceParameter<'a, E> for ::sqlx::ty_match::WrapSame<&'a [E], &&&'a [E]> {}
            }
            use sqlx::SliceParameter as _;
            sqlx::$query!($($tokens)*)
        }
    };
}
