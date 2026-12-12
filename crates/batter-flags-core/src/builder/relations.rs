use super::CatalogBuilder;
use crate::{
    declaration::{Invariant, InvariantRule},
    error::BuildError,
    handle::{Flag, Handle},
    value::{FlagValue, Toggle, is_aliased},
};

struct Side<'a> {
    handle: &'a Handle,
    variant: &'static str,
    aliased: bool,
}

fn side<F: Flag>(flag: &F, value: F::Value) -> Side<'_> {
    Side {
        handle: flag.handle(),
        variant: value.variant(),
        aliased: is_aliased(value),
    }
}

impl CatalogBuilder {
    /// Requires `other` to be `then` whenever `flag` is `when`. Declare the reverse separately.
    /// A violation prevents declared startup or holds the offending published entry.
    ///
    /// # Errors
    /// Rejects foreign handles, self-references, aliased or undeclared values, duplicate rules
    /// and rules violated by code defaults.
    ///
    /// ```
    /// use batter_flags_core::{CatalogBuilder, SettingsPrefix, Toggle};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let (mut builder, _, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
    /// let ledger_v2 = builder.mode_flag("ledger_v2", Toggle::Off).declare()?;
    /// let ledger_audit = builder.mode_flag("ledger_audit", Toggle::Off).declare()?;
    ///
    /// builder.requires(&ledger_v2, Toggle::On, &ledger_audit, Toggle::On)?;
    /// builder.requires(&ledger_audit, Toggle::On, &ledger_v2, Toggle::On)?;
    ///
    /// let catalog = builder.build();
    /// assert_eq!(catalog.declaration("ledger_v2").unwrap().invariants().len(), 1);
    /// assert_eq!(catalog.declaration("ledger_audit").unwrap().invariants().len(), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn requires<A: Flag, B: Flag>(
        &mut self,
        flag: &A,
        when: A::Value,
        other: &B,
        then: B::Value,
    ) -> Result<(), BuildError> {
        self.relate(InvariantRule::Requires, side(flag, when), side(other, then))
    }

    /// Forbids `flag` at `when` and `other` at `then` from occurring together. One call covers
    /// both directions.
    ///
    /// # Errors
    /// As for [`requires`](Self::requires).
    pub fn conflicts<A: Flag, B: Flag>(
        &mut self,
        flag: &A,
        when: A::Value,
        other: &B,
        then: B::Value,
    ) -> Result<(), BuildError> {
        self.relate(
            InvariantRule::Conflicts,
            side(flag, when),
            side(other, then),
        )
    }

    /// Requires both toggles to be on or both off. For enum flags, use
    /// [`requires`](Self::requires) in each direction.
    ///
    /// # Errors
    /// As for [`requires`](Self::requires).
    ///
    /// ```compile_fail,E0271
    /// # use batter_flags_core::{CatalogBuilder, FlagValue, SettingsPrefix, Toggle};
    /// # #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    /// # enum Checkout { Classic, Express }
    /// # impl FlagValue for Checkout {
    /// #     const VARIANTS: &'static [&'static str] = &["classic", "express"];
    /// #     fn variant(self) -> &'static str { match self { Self::Classic => "classic", Self::Express => "express" } }
    /// #     fn from_variant(v: &str) -> Option<Self> { match v { "classic" => Some(Self::Classic), "express" => Some(Self::Express), _ => None } }
    /// # }
    /// # let (mut builder, _serving, _hosted) =
    /// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    /// let toggle = builder.mode_flag("toggle", Toggle::Off).declare().unwrap();
    /// let checkout = builder.mode_flag("checkout", Checkout::Classic).declare().unwrap();
    /// let _ = builder.both_or_none(&toggle, &checkout);
    /// ```
    pub fn both_or_none<A, B>(&mut self, flag: &A, other: &B) -> Result<(), BuildError>
    where
        A: Flag<Value = Toggle>,
        B: Flag<Value = Toggle>,
    {
        self.relate(
            InvariantRule::BothOrNone,
            side(flag, Toggle::On),
            side(other, Toggle::On),
        )
    }

    fn relate(
        &mut self,
        rule: InvariantRule,
        flag: Side<'_>,
        other: Side<'_>,
    ) -> Result<(), BuildError> {
        let key = flag.handle.key().clone();
        for side in [&flag, &other] {
            if side.handle.catalog() != self.id {
                return Err(BuildError::ForeignHandle {
                    key,
                    handle: side.handle.key().clone(),
                });
            }
        }
        if flag.handle.index() == other.handle.index() {
            return Err(BuildError::SelfInvariant { key });
        }
        for side in [&flag, &other] {
            if side.aliased {
                return Err(BuildError::AliasedValue {
                    key,
                    flag: side.handle.key().clone(),
                    variant: side.variant,
                });
            }
            if !self.entries[side.handle.index()]
                .variants
                .contains(&side.variant)
            {
                return Err(BuildError::UndeclaredVariant {
                    key,
                    flag: side.handle.key().clone(),
                    variant: side.variant,
                });
            }
        }
        let invariant = Invariant {
            rule,
            flag: key.clone(),
            variant: flag.variant,
            other: other.handle.key().clone(),
            other_variant: other.variant,
        };
        let (entry, other_entry) = (
            &self.entries[flag.handle.index()],
            &self.entries[other.handle.index()],
        );
        if entry.invariants.contains(&invariant) {
            return Err(BuildError::DuplicateInvariant {
                key,
                rule,
                other: invariant.other,
            });
        }
        let defaults = (
            entry.default_variant.unwrap_or_default(),
            other_entry.default_variant.unwrap_or_default(),
        );
        if !invariant.holds(defaults.0, defaults.1) {
            return Err(BuildError::DefaultsViolateInvariant {
                key,
                rule,
                other: invariant.other,
            });
        }
        let entry = &mut self.entries[flag.handle.index()];
        let mut invariants = std::mem::take(&mut entry.invariants).into_vec();
        invariants.push(invariant);
        invariants.sort_unstable();
        entry.invariants = invariants.into_boxed_slice();
        Ok(())
    }
}
