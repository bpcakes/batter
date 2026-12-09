macro_rules! statements {
    (@munch [$($done:tt)*]) => {
        statements!(@emit $($done)*);
    };
    (@munch [$($done:tt)*]
        $(#[$attribute:meta])* $name:ident = $reader:ident!($path:literal); $($rest:tt)*
    ) => {
        statements!(@only_include_str $reader);
        statements!(@munch [$($done)* { [$(#[$attribute])*] $name $reader $path }] $($rest)*);
    };
    (@munch [$($done:tt)*]
        $(#[$attribute:meta])* $name:ident = $sql:literal; $($rest:tt)*
    ) => {
        statements!(@munch [$($done)* { [$(#[$attribute])*] $name literal $sql }] $($rest)*);
    };
    (@munch [$($done:tt)*] $($rest:tt)+) => {
        compile_error!(
            "a statement's text is a string literal or include_str! of a literal .sql path"
        );
    };
    (@only_include_str include_str) => {};
    (@only_include_str $other:ident) => {
        compile_error!("a statement may include its text only with include_str!");
    };
    // Text and file come from the one literal each entry carries, so even a
    // direct `@emit` cannot name a constant: an entry it cannot read falls
    // through to the catch-all, whose `@munch` rejects it. An included
    // entry's kind is the family file's own reader, checked again here.
    (@text literal $sql:literal) => { $sql };
    (@text $reader:ident $path:literal) => {{
        statements!(@only_include_str $reader);
        ::core::$reader!($path)
    }};
    (@file literal $sql:literal) => { None };
    (@file $reader:ident $path:literal) => { Some($path) };
    (@emit $({ [$($attribute:tt)*] $name:ident $kind:ident $value:literal })+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[allow(
            non_camel_case_types,
            clippy::upper_case_acronyms,
            reason = "each variant is named like the constant call sites use"
        )]
        pub(crate) enum Id {
            $($name,)+
        }

        impl Id {
            #[cfg(test)]
            pub(crate) const ALL: &[Self] = &[$(Self::$name),+];

            pub(crate) const fn sql(self) -> &'static str {
                match self {
                    $(Self::$name => statements!(@text $kind $value),)+
                }
            }

            #[cfg(test)]
            pub(crate) const fn name(self) -> &'static str {
                match self {
                    $(Self::$name => stringify!($name),)+
                }
            }

            #[cfg(test)]
            pub(crate) const fn file(self) -> Option<&'static str> {
                match self {
                    $(Self::$name => statements!(@file $kind $value),)+
                }
            }
        }

        $(
            $($attribute)*
            pub(crate) const $name: $crate::statements::Statement = Id::$name.statement();
        )+
    };
    ($($input:tt)+) => {
        statements!(@munch [] $($input)+);
    };
}

macro_rules! families {
    ($($family:ident => $module:ident),+ $(,)?) => {
        $(pub(crate) mod $module;)+

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum Statement {
            $($family($module::Id),)+
        }

        $(
            impl $module::Id {
                const fn statement(self) -> Statement {
                    Statement::$family(self)
                }
            }
        )+

        impl Statement {
            pub(crate) const fn sql(self) -> &'static str {
                match self {
                    $(Self::$family(id) => id.sql(),)+
                }
            }

            #[cfg(test)]
            pub(crate) const fn file(self) -> Option<&'static str> {
                match self {
                    $(Self::$family(id) => id.file(),)+
                }
            }

            #[cfg(test)]
            fn name(self) -> String {
                match self {
                    $(Self::$family(id) => format!(concat!(stringify!($module), "::{}"), id.name()),)+
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn all() -> Vec<(String, Statement)> {
            let mut all = Vec::new();
            $(all.extend($module::Id::ALL.iter().map(|id| id.statement()));)+
            all.into_iter().map(|statement| (statement.name(), statement)).collect()
        }
    };
}

families! {
    Attempts => attempts,
    FixedWindow => fixed_window,
    Gcra => gcra,
    Session => session,
}

#[cfg(test)]
mod live;
#[cfg(test)]
mod probes;
#[cfg(test)]
mod tests;
