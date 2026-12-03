//! Internal expansion helper for checked decision query macros.

/// Internal expansion helper for checked decision query macros.
#[doc(hidden)]
#[macro_export]
macro_rules! __decision_query_expand {
    (
        @peel
        mode = $mode:ident,
        out = [$($out:tt)*],
        src = [$($src:tt)*],
        bound = [$($bound:ident)*],
        rest = [$head:expr $(, $tail:expr)*],
    ) => {
        match $head {
            arg => $crate::__decision_query_expand!(
                @peel
                mode = $mode,
                out = [$($out)*],
                src = [$($src)*],
                bound = [$($bound)* arg],
                rest = [$($tail),*],
            ),
        }
    };

    (
        @peel
        mode = execute,
        out = [],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        let __builder = $crate::__decision_query::execute(
            || ::sqlx::query!(
                $sql $(+ $more)*
                $(, $crate::__decision_query::phantom(&$arg))*
            ),
            __sql,
        );
        __builder $(.bind($arg))*.finish()
    }};

    (
        @peel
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
        let __builder = $crate::__decision_query::execute(
            || ::sqlx::query_file!(
                $path
                $(, $crate::__decision_query::phantom(&$arg))*
            ),
            __sql,
        );
        __builder $(.bind($arg))*.finish()
    }};

    (
        @peel
        mode = scalar,
        out = [],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        let __builder = $crate::__decision_query::scalar(
            || ::sqlx::query_scalar!(
                $sql $(+ $more)*
                $(, $crate::__decision_query::phantom(&$arg))*
            ),
            __sql,
        );
        __builder $(.bind($arg))*.finish()
    }};

    (
        @peel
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
        let __builder = $crate::__decision_query::scalar(
            || ::sqlx::query_file_scalar!(
                $path
                $(, $crate::__decision_query::phantom(&$arg))*
            ),
            __sql,
        );
        __builder $(.bind($arg))*.finish()
    }};

    (
        @peel
        mode = row,
        out = [[$($lead:tt)*] [$($seg:ident)::+] { $($field:ident),+ }],
        src = [inline ($sql:literal $(+ $more:literal)*)],
        bound = [$($arg:ident)*],
        rest = [],
    ) => {{
        let __sql: &'static ::core::primitive::str = ::core::concat!($sql $(, $more)*);
        $crate::__decision_query::record_witness(|| ::sqlx::query!(
            $sql $(+ $more)*
            $(, $crate::__decision_query::phantom(&$arg))*
        ))
        .check_fields(|__row| $($lead)* $($seg)::+ {
            $($field: __row.$field),*
        });
        let __builder = $crate::__decision_query::row(
            || ::sqlx::query_as!(
                $($lead)* $($seg)::+,
                $sql $(+ $more)*
                $(, $crate::__decision_query::phantom(&$arg))*
            ),
            __sql,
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
        );
        __builder $(.bind($arg))*.finish()
    }};

    (
        @peel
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
            $(, $crate::__decision_query::phantom(&$arg))*
        ))
        .check_fields(|__row| $($lead)* $($seg)::+ {
            $($field: __row.$field),*
        });
        let __builder = $crate::__decision_query::row(
            || ::sqlx::query_file_as!(
                $($lead)* $($seg)::+,
                $path
                $(, $crate::__decision_query::phantom(&$arg))*
            ),
            __sql,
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
        );
        __builder $(.bind($arg))*.finish()
    }};
}
