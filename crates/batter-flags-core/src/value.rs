use std::{any::TypeId, fmt, hash::Hash};

use crate::key::KeyError;

/// A closed set of nonsecret flag values. Declare unique names matching `[a-z][a-z0-9_]{0,63}`
/// in order and map each name to its value and back. Use [`Toggle`] for two-state flags.
///
/// ```
/// use batter_flags_core::FlagValue;
///
/// #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
/// enum Checkout {
///     Classic,
///     Express,
/// }
///
/// impl FlagValue for Checkout {
///     const VARIANTS: &'static [&'static str] = &["classic", "express"];
///
///     fn variant(self) -> &'static str {
///         match self {
///             Self::Classic => "classic",
///             Self::Express => "express",
///         }
///     }
///
///     fn from_variant(variant: &str) -> Option<Self> {
///         match variant {
///             "classic" => Some(Self::Classic),
///             "express" => Some(Self::Express),
///             _ => None,
///         }
///     }
/// }
/// ```
///
/// ```compile_fail,E0277
/// use batter_flags_core::{CatalogBuilder, CivilDate, Expiry, SettingsPrefix};
///
/// let (mut builder, _serving, _hosted) =
///     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// let expiry = Expiry::on(CivilDate::new(2027, 1, 1).unwrap());
/// let _flag = builder
///     .release_flag::<String>("greeting", String::from("hello"), expiry)
///     .declare();
/// ```
///
/// ```compile_fail,E0277
/// use batter_flags_core::{CatalogBuilder, SettingsPrefix};
///
/// let (mut builder, _serving, _hosted) =
///     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// let _flag = builder.mode_flag("strict_mode", false).declare();
/// ```
pub trait FlagValue: Copy + Eq + Hash + fmt::Debug + Send + Sync + 'static {
    /// The closed, ordered list of variant names.
    const VARIANTS: &'static [&'static str];

    /// This value's variant name, one of [`VARIANTS`](Self::VARIANTS).
    fn variant(self) -> &'static str;

    /// The value for a variant name, or `None` for an undeclared name.
    fn from_variant(variant: &str) -> Option<Self>;
}

/// Two-state flag stored as `off` or `on` in digests, manifests and rows.
/// [`from_setting`](Self::from_setting) also accepts boolean spellings.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Toggle {
    /// The closed state.
    Off,
    /// The open state.
    On,
}

impl Toggle {
    /// Accepts `true` or `on` and `false` or `off` in any ASCII case. All other inputs,
    /// including surrounding whitespace, return `None`.
    ///
    /// ```
    /// use batter_flags_core::Toggle;
    ///
    /// assert_eq!(Toggle::from_setting("TRUE"), Some(Toggle::On));
    /// assert_eq!(Toggle::from_setting("off"), Some(Toggle::Off));
    /// assert_eq!(Toggle::from_setting("On"), Some(Toggle::On));
    /// assert_eq!(Toggle::from_setting(" true"), None);
    /// assert_eq!(Toggle::from_setting("1"), None);
    /// ```
    pub fn from_setting(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("on") {
            Some(Self::On)
        } else if text.eq_ignore_ascii_case("false") || text.eq_ignore_ascii_case("off") {
            Some(Self::Off)
        } else {
            None
        }
    }
}

impl FlagValue for Toggle {
    const VARIANTS: &'static [&'static str] = &["off", "on"];

    fn variant(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }

    fn from_variant(variant: &str) -> Option<Self> {
        match variant {
            "off" => Some(Self::Off),
            "on" => Some(Self::On),
            _ => None,
        }
    }
}

/// Stable value-type tag used in storage. Application enums share the `enum` tag regardless of
/// their Rust names.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum ValueType {
    /// A [`Toggle`].
    Toggle,
    /// An application enum implementing [`FlagValue`].
    Enum,
    /// A kill switch, which has no [`FlagValue`].
    Switch,
}

impl ValueType {
    /// The stable tag the digest and manifest carry.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Enum => "enum",
            Self::Switch => "switch",
        }
    }

    /// The tag of a flag value type.
    pub fn of<T: FlagValue>() -> Self {
        if TypeId::of::<T>() == TypeId::of::<Toggle>() {
            Self::Toggle
        } else {
            Self::Enum
        }
    }
}

/// Why a [`FlagValue`] implementation's variant list was refused.
#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
pub enum VariantsError {
    /// `VARIANTS` was empty.
    #[error("a flag value needs at least one variant")]
    Empty,
    /// A variant name broke the key grammar.
    #[error("variant {variant:?} is not a valid name: {cause}")]
    Invalid {
        /// The offending name.
        variant: Box<str>,
        /// Why it is invalid.
        cause: KeyError,
    },
    /// A variant name appeared twice.
    #[error("variant {variant:?} is listed twice")]
    Duplicate {
        /// The repeated name.
        variant: Box<str>,
    },
    /// `from_variant` and `variant` disagreed for a listed name.
    #[error("variant {variant:?} does not round-trip through from_variant and variant")]
    NotRoundTrip {
        /// The name that failed to round-trip.
        variant: Box<str>,
    },
    /// The default value's variant is not in `VARIANTS`.
    #[error("default variant {variant:?} is not declared in VARIANTS")]
    DefaultUndeclared {
        /// The default's variant name.
        variant: Box<str>,
    },
    /// The default value names a listed variant that `from_variant` maps to
    /// a different value, so two values share that name.
    #[error("the default names variant {variant:?}, which from_variant maps to a different value")]
    AliasedDefault {
        /// The shared variant name.
        variant: Box<str>,
    },
}

pub(crate) fn check_variants<T: FlagValue>(default: T) -> Result<usize, VariantsError> {
    if T::VARIANTS.is_empty() {
        return Err(VariantsError::Empty);
    }
    for (index, variant) in T::VARIANTS.iter().enumerate() {
        if let Err(cause) = crate::key::FlagKey::new(variant) {
            return Err(VariantsError::Invalid {
                variant: Box::from(*variant),
                cause,
            });
        }
        if T::VARIANTS[..index].contains(variant) {
            return Err(VariantsError::Duplicate {
                variant: Box::from(*variant),
            });
        }
        if T::from_variant(variant).map(FlagValue::variant) != Some(*variant) {
            return Err(VariantsError::NotRoundTrip {
                variant: Box::from(*variant),
            });
        }
    }
    let name = default.variant();
    let index = T::VARIANTS
        .iter()
        .position(|variant| *variant == name)
        .ok_or_else(|| VariantsError::DefaultUndeclared {
            variant: Box::from(name),
        })?;
    if is_aliased(default) {
        return Err(VariantsError::AliasedDefault {
            variant: Box::from(name),
        });
    }
    Ok(index)
}

pub(crate) fn is_aliased<T: FlagValue>(value: T) -> bool {
    let name = value.variant();
    T::VARIANTS.contains(&name) && T::from_variant(name) != Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum Broken {
        A,
    }

    impl FlagValue for Broken {
        const VARIANTS: &'static [&'static str] = &["a", "b"];

        fn variant(self) -> &'static str {
            "a"
        }

        fn from_variant(variant: &str) -> Option<Self> {
            (variant == "a").then_some(Self::A)
        }
    }

    #[test]
    fn toggle_tags_and_literals_are_fixed() {
        assert_eq!(ValueType::of::<Toggle>(), ValueType::Toggle);
        assert_eq!(ValueType::of::<Broken>(), ValueType::Enum);
        assert_eq!(check_variants(Toggle::On), Ok(1));
        assert_eq!(check_variants(Toggle::Off), Ok(0));
    }

    #[test]
    fn toggles_accept_both_spellings_in_any_case_and_nothing_else() {
        for on in ["true", "TRUE", "True", "on", "ON", "oN"] {
            assert_eq!(Toggle::from_setting(on), Some(Toggle::On), "{on}");
        }
        for off in ["false", "FALSE", "False", "off", "OFF", "oFf"] {
            assert_eq!(Toggle::from_setting(off), Some(Toggle::Off), "{off}");
        }
        for refused in [
            "", " ", "1", "0", "yes", "no", "enabled", " true", "true ", "ture", "on\n", "t", "of",
        ] {
            assert_eq!(Toggle::from_setting(refused), None, "{refused:?}");
        }
        assert_eq!(Toggle::from_setting("\u{130}"), None);
    }

    #[test]
    fn inconsistent_value_types_are_refused() {
        assert_eq!(
            check_variants(Broken::A),
            Err(VariantsError::NotRoundTrip {
                variant: Box::from("b")
            })
        );
    }
}
