use std::{fmt, marker::PhantomData};

mod policy;
pub use policy::{Assigned, Unassigned};

use super::{
    CatalogBuilder,
    draft::{Draft, Shape},
};
use crate::{
    date::Expiry,
    declaration::{Kind, SafeState, StaleRule},
    error::BuildError,
    handle::{KillSwitch, ModeFlag, ReleaseFlag},
    value::{FlagValue, ValueType, check_variants, is_aliased},
    vocabulary::ProcessKind,
};

/// Initial declaration state in which every process kind owns the flag.
pub enum Everyone {}

/// Ownership restricted by `owned_only_by`. Only restricted release and mode flags can grant
/// pin replay to non-owners through `pinned_by`.
pub enum Restricted {}

macro_rules! common_setters {
    () => {
        /// Requires a setting at startup for owning processes within the permitted environment
        /// class. Otherwise an absent setting uses the code default or switch safe state.
        pub fn required(mut self) -> Self {
            self.draft.require_absence();
            self
        }

        /// Marks this declaration as requiring a coordinated change across processes.
        /// Deployment tooling must coordinate the change.
        pub fn coordinated(mut self) -> Self {
            self.draft.coordinate();
            self
        }
    };
}

macro_rules! flag_setters {
    () => {
        /// Requires nonempty settings outside the flag prefix when declared mode selects
        /// `variant`. Supply a nonempty list of distinct names once per nondefault variant.
        /// Values are discarded.
        pub fn requires_settings(mut self, variant: T, names: &[&'static str]) -> Self {
            if is_aliased(variant) {
                self.draft.fail(|key| BuildError::AliasedValue {
                    flag: key.clone(),
                    key,
                    variant: variant.variant(),
                });
                return self;
            }
            self.draft
                .requires_settings(variant.variant(), self.default.variant(), names);
            self
        }

        fn shape(&self, kind: Kind, expiry: Option<Expiry>) -> Shape {
            Shape {
                kind,
                value_type: ValueType::of::<T>(),
                variants: T::VARIANTS,
                default_variant: Some(self.default.variant()),
                expiry,
                safe_state: None,
                stale_rule: None,
            }
        }
    };
}

fn checked_draft<'b, T: FlagValue>(
    builder: &'b mut CatalogBuilder,
    key: &str,
    default: T,
) -> Draft<'b> {
    let mut draft = Draft::new(builder, key, T::VARIANTS);
    if let Err(cause) = check_variants(default) {
        draft.fail(|key| BuildError::InvalidVariants { key, cause });
    }
    draft
}

/// A temporary flag with a code default and mandatory [`Expiry`]. All process kinds own it
/// until [`owned_only_by`](Self::owned_only_by) restricts it.
///
/// ```compile_fail,E0061
/// # use batter_flags_core::{CatalogBuilder, SettingsPrefix, Toggle};
/// # let (mut builder, _serving, _hosted) =
/// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// let _flag = builder.release_flag("new_checkout", Toggle::Off).declare();
/// ```
#[must_use = "a declaration takes effect only when `declare` is called"]
pub struct ReleaseDeclaration<'b, T: FlagValue, O = Everyone, E = Unassigned, G = Unassigned> {
    draft: Draft<'b>,
    default: T,
    expiry: Expiry,
    ownership: PhantomData<fn() -> O>,
    environment: PhantomData<fn() -> E>,
    governance: PhantomData<fn() -> G>,
}

impl<'b, T: FlagValue> ReleaseDeclaration<'b, T> {
    pub(super) fn new(
        builder: &'b mut CatalogBuilder,
        key: &str,
        default: T,
        expiry: Expiry,
    ) -> Self {
        Self {
            draft: checked_draft(builder, key, default),
            default,
            expiry,
            ownership: PhantomData,
            environment: PhantomData,
            governance: PhantomData,
        }
    }
}

impl<'b, T: FlagValue, E, G> ReleaseDeclaration<'b, T, Everyone, E, G> {
    /// Restricts ownership to `kind`, which starts the list of owners. See
    /// [`ModeDeclaration::owned_only_by`].
    pub fn owned_only_by(
        mut self,
        kind: &ProcessKind,
    ) -> ReleaseDeclaration<'b, T, Restricted, E, G> {
        self.draft.owned_only_by(kind);
        ReleaseDeclaration {
            draft: self.draft,
            default: self.default,
            expiry: self.expiry,
            ownership: PhantomData,
            environment: PhantomData,
            governance: PhantomData,
        }
    }
}

impl<T: FlagValue, E, G> ReleaseDeclaration<'_, T, Restricted, E, G> {
    /// Adds an owner. See [`ModeDeclaration::and_owned_by`].
    pub fn and_owned_by(mut self, kind: &ProcessKind) -> Self {
        self.draft.add_owner(kind);
        self
    }

    /// Adds a kind that may resolve this flag's pins without owning it. See
    /// [`ModeDeclaration::pinned_by`].
    pub fn pinned_by(mut self, kind: &ProcessKind) -> Self {
        self.draft.add_pin_reader(kind);
        self
    }
}

impl<T: FlagValue, O, E, G> ReleaseDeclaration<'_, T, O, E, G> {
    common_setters!();
    flag_setters!();

    /// Validates the release flag and returns its handle.
    ///
    /// # Errors
    /// Returns the first declaration error, duplicate key or retired setting name.
    pub fn declare(self) -> Result<ReleaseFlag<T>, BuildError> {
        let shape = self.shape(Kind::Release, Some(self.expiry));
        let default = self.default;
        self.draft
            .finish(&shape)
            .map(|handle| ReleaseFlag::mint(handle, default))
    }
}

/// A permanent mode flag with a code default, no expiry and no governing switch. All process
/// kinds own it until [`owned_only_by`](Self::owned_only_by) restricts it.
///
/// ```
/// use batter_flags_core::{CatalogBuilder, SettingsPrefix, Toggle};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut builder, _, development) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "development")?;
/// builder.environment_class("hosted")?;
///
/// let ledger_v2 = builder
///     .mode_flag("ledger_v2", Toggle::Off)
///     .required()
///     .coordinated()
///     .declare()?;
/// let ledger_audit = builder.mode_flag("ledger_audit", Toggle::Off).declare()?;
/// let debug_panel = builder
///     .mode_flag("debug_panel", Toggle::Off)
///     .only_in(&development)
///     .declare()?;
///
/// builder.both_or_none(&ledger_audit, &ledger_v2)?;
/// builder.requires(&debug_panel, Toggle::On, &ledger_audit, Toggle::On)?;
/// builder.conflicts(&debug_panel, Toggle::On, &ledger_v2, Toggle::Off)?;
/// let catalog = builder.build();
/// assert_eq!(catalog.declaration("debug_panel").unwrap().invariants().len(), 2);
/// # Ok(())
/// # }
/// ```
///
/// ```compile_fail,E0599
/// # use batter_flags_core::{CatalogBuilder, SafeState, SettingsPrefix, StaleRule, Toggle};
/// # let (mut builder, _serving, _hosted) =
/// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// let halt = builder
///     .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .declare()
///     .unwrap();
/// let _mode = builder.mode_flag("strict_mode", Toggle::Off).governed_by(&halt);
/// ```
#[must_use = "a declaration takes effect only when `declare` is called"]
pub struct ModeDeclaration<'b, T: FlagValue, O = Everyone, E = Unassigned> {
    draft: Draft<'b>,
    default: T,
    ownership: PhantomData<fn() -> (O, E)>,
}

impl<'b, T: FlagValue> ModeDeclaration<'b, T> {
    pub(super) fn new(builder: &'b mut CatalogBuilder, key: &str, default: T) -> Self {
        Self {
            draft: checked_draft(builder, key, default),
            default,
            ownership: PhantomData,
        }
    }
}

impl<'b, T: FlagValue, E> ModeDeclaration<'b, T, Everyone, E> {
    /// Restricts live evaluation and settings to owners, starting with this catalog’s `kind`.
    /// Use [`and_owned_by`](ModeDeclaration::and_owned_by) to add owners.
    ///
    /// ```compile_fail,E0599
    /// # use batter_flags_core::{CatalogBuilder, SettingsPrefix, Toggle};
    /// # let (mut builder, serving, _hosted) =
    /// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    /// # let worker = builder.process_kind("worker").unwrap();
    /// let _ = builder
    ///     .mode_flag("strict_mode", Toggle::Off)
    ///     .owned_only_by(&serving)
    ///     .owned_only_by(&worker);
    /// ```
    pub fn owned_only_by(mut self, kind: &ProcessKind) -> ModeDeclaration<'b, T, Restricted, E> {
        self.draft.owned_only_by(kind);
        ModeDeclaration {
            draft: self.draft,
            default: self.default,
            ownership: PhantomData,
        }
    }
}

impl<T: FlagValue, E> ModeDeclaration<'_, T, Restricted, E> {
    /// Adds an owner. Adding a kind already listed changes nothing.
    pub fn and_owned_by(mut self, kind: &ProcessKind) -> Self {
        self.draft.add_owner(kind);
        self
    }

    /// Allows a non-owner to resolve pins after ownership is restricted. This grants no live
    /// evaluation or setting access. The catalog rejects a kind listed as both owner and pin
    /// reader.
    ///
    /// ```compile_fail,E0599
    /// # use batter_flags_core::{CatalogBuilder, SettingsPrefix, Toggle};
    /// # let (mut builder, _serving, _hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    /// # let worker = builder.process_kind("worker").unwrap();
    /// let _ = builder
    ///     .mode_flag("strict_mode", Toggle::Off)
    ///     .pinned_by(&worker);
    /// ```
    pub fn pinned_by(mut self, kind: &ProcessKind) -> Self {
        self.draft.add_pin_reader(kind);
        self
    }
}

impl<T: FlagValue, O, E> ModeDeclaration<'_, T, O, E> {
    common_setters!();
    flag_setters!();

    /// Validates the mode flag and returns its handle.
    ///
    /// # Errors
    /// Returns the first declaration error, duplicate key or retired setting name.
    pub fn declare(self) -> Result<ModeFlag<T>, BuildError> {
        let shape = self.shape(Kind::Mode, None);
        let default = self.default;
        self.draft
            .finish(&shape)
            .map(|handle| ModeFlag::mint(handle, default))
    }
}

/// A permanent switch with a [`SafeState`] and [`StaleRule`]. All process kinds own it unless
/// restricted. Switches cannot be pinned or targeted by subject or environment.
///
/// ```compile_fail,E0599
/// # use batter_flags_core::{CatalogBuilder, SafeState, SettingsPrefix, StaleRule};
/// # let (mut builder, _serving, _hosted) =
/// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// let _halt = builder
///     .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .percentage(50)
///     .declare();
/// ```
///
/// ```compile_fail,E0599
/// # use batter_flags_core::{CatalogBuilder, SafeState, SettingsPrefix, StaleRule};
/// # let (mut builder, _serving, _hosted) =
/// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// # let worker = builder.process_kind("worker").unwrap();
/// let _halt = builder
///     .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .owned_only_by(&worker)
///     .pinned_by(&worker)
///     .declare();
/// ```
///
/// ```compile_fail,E0599
/// # use batter_flags_core::{CatalogBuilder, SafeState, SettingsPrefix, StaleRule};
/// # let (mut builder, _serving, _hosted) =
/// #     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
/// # let development = builder.environment_class("development").unwrap();
/// let _halt = builder
///     .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .only_in(&development)
///     .declare();
/// ```
#[must_use = "a declaration takes effect only when `declare` is called"]
pub struct SwitchDeclaration<'b, O = Everyone> {
    draft: Draft<'b>,
    safe_state: SafeState,
    stale_rule: StaleRule,
    ownership: PhantomData<fn() -> O>,
}

impl<'b> SwitchDeclaration<'b> {
    pub(super) fn new(
        builder: &'b mut CatalogBuilder,
        key: &str,
        safe_state: SafeState,
        stale_rule: StaleRule,
    ) -> Self {
        Self {
            draft: Draft::new(builder, key, &[]),
            safe_state,
            stale_rule,
            ownership: PhantomData,
        }
    }

    /// Restricts ownership to `kind`, which starts the list of owners. See
    /// [`ModeDeclaration::owned_only_by`].
    pub fn owned_only_by(mut self, kind: &ProcessKind) -> SwitchDeclaration<'b, Restricted> {
        self.draft.owned_only_by(kind);
        SwitchDeclaration {
            draft: self.draft,
            safe_state: self.safe_state,
            stale_rule: self.stale_rule,
            ownership: PhantomData,
        }
    }
}

impl SwitchDeclaration<'_, Restricted> {
    /// Adds an owner. See [`ModeDeclaration::and_owned_by`].
    pub fn and_owned_by(mut self, kind: &ProcessKind) -> Self {
        self.draft.add_owner(kind);
        self
    }
}

impl<O> SwitchDeclaration<'_, O> {
    common_setters!();

    /// Validates the switch and returns its handle.
    ///
    /// # Errors
    /// Returns the first declaration error, duplicate key or retired setting name.
    pub fn declare(self) -> Result<KillSwitch, BuildError> {
        let shape = Shape {
            kind: Kind::Switch,
            value_type: ValueType::Switch,
            variants: &[],
            default_variant: None,
            expiry: None,
            safe_state: Some(self.safe_state),
            stale_rule: Some(self.stale_rule),
        };
        let safe_state = self.safe_state;
        self.draft
            .finish(&shape)
            .map(|handle| KillSwitch::mint(handle, safe_state))
    }
}

impl<T: FlagValue, O, E, G> fmt::Debug for ReleaseDeclaration<'_, T, O, E, G> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_draft(formatter, "ReleaseDeclaration", &self.draft)
    }
}

impl<T: FlagValue, O, E> fmt::Debug for ModeDeclaration<'_, T, O, E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_draft(formatter, "ModeDeclaration", &self.draft)
    }
}

impl<O> fmt::Debug for SwitchDeclaration<'_, O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_draft(formatter, "SwitchDeclaration", &self.draft)
    }
}

fn debug_draft(formatter: &mut fmt::Formatter<'_>, name: &str, draft: &Draft<'_>) -> fmt::Result {
    formatter
        .debug_struct(name)
        .field("key", &draft.key().map(crate::FlagKey::as_str))
        .finish_non_exhaustive()
}
