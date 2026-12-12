mod draft;
mod kinds;
mod relations;

use std::{collections::BTreeMap, fmt, sync::Arc};

pub use kinds::{
    Assigned, Everyone, ModeDeclaration, ReleaseDeclaration, Restricted, SwitchDeclaration,
    Unassigned,
};

use crate::{
    catalog::{Catalog, Retired},
    date::Expiry,
    declaration::{Entry, SafeState, StaleRule},
    error::BuildError,
    key::{FlagKey, KeyError, SettingName, SettingsPrefix},
    value::FlagValue,
    vocabulary::{CatalogId, EnvironmentClass, ProcessKind},
};

/// Builds the catalog and issues typed handles when a declaration succeeds. Use both handles to
/// define relationships before calling [`build`](Self::build).
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, CivilDate, Expiry, SafeState, SettingsPrefix, StaleRule, Toggle,
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut builder, serving, _hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let worker = builder.process_kind("worker")?;
///
/// let checkout_halt = builder
///     .kill_switch("checkout_halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .declare()?;
/// let new_checkout = builder
///     .release_flag("new_checkout", Toggle::Off, Expiry::on(CivilDate::new(2027, 3, 31)?))
///     .owned_only_by(&serving)
///     .pinned_by(&worker)
///     .governed_by(&checkout_halt)
///     .requires_settings(Toggle::On, &["PAYMENT_API_URL"])
///     .declare()?;
/// builder.retired("ENABLE_NEW_CHECKOUT", "set FLAG_NEW_CHECKOUT instead")?;
///
/// let catalog = builder.build();
/// assert_eq!(catalog.declaration("new_checkout").unwrap().setting_name().as_str(), "FLAG_NEW_CHECKOUT");
/// assert_eq!(catalog.owned_by(&serving)?.count(), 2);
/// # let _ = new_checkout;
/// # Ok(())
/// # }
/// ```
pub struct CatalogBuilder {
    pub(crate) id: CatalogId,
    pub(crate) prefix: SettingsPrefix,
    pub(crate) process_kinds: Vec<ProcessKind>,
    pub(crate) environment_classes: Vec<EnvironmentClass>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) keys: BTreeMap<FlagKey, usize>,
    pub(crate) retired: BTreeMap<SettingName, Retired>,
}

impl CatalogBuilder {
    /// Starts a catalog with a settings prefix, process kind and environment class. Declared
    /// mode rejects unknown names under this prefix.
    ///
    /// # Errors
    /// Rejects invalid process or environment names.
    pub fn new(
        prefix: SettingsPrefix,
        process_kind: &str,
        environment_class: &str,
    ) -> Result<(Self, ProcessKind, EnvironmentClass), BuildError> {
        let mut builder = Self {
            id: CatalogId::mint(),
            prefix,
            process_kinds: Vec::new(),
            environment_classes: Vec::new(),
            entries: Vec::new(),
            keys: BTreeMap::new(),
            retired: BTreeMap::new(),
        };
        let kind = builder.process_kind(process_kind)?;
        let class = builder.environment_class(environment_class)?;
        Ok((builder, kind, class))
    }

    /// Declares a process kind and returns its catalog handle.
    ///
    /// # Errors
    /// The name must be unique and match `[a-z][a-z0-9_]{0,63}`.
    pub fn process_kind(&mut self, name: &str) -> Result<ProcessKind, BuildError> {
        let name = vocabulary_name(name).map_err(|cause| BuildError::InvalidProcessKind {
            name: Box::from(name),
            cause,
        })?;
        if self.process_kinds.iter().any(|kind| kind.name() == &*name) {
            return Err(BuildError::DuplicateProcessKind {
                name: Box::from(&*name),
            });
        }
        let kind = ProcessKind::mint(self.id, self.process_kinds.len(), name);
        self.process_kinds.push(kind.clone());
        Ok(kind)
    }

    /// Declares an environment class and returns its catalog handle.
    ///
    /// # Errors
    /// The name must be unique and match `[a-z][a-z0-9_]{0,63}`.
    pub fn environment_class(&mut self, name: &str) -> Result<EnvironmentClass, BuildError> {
        let name = vocabulary_name(name).map_err(|cause| BuildError::InvalidEnvironmentClass {
            name: Box::from(name),
            cause,
        })?;
        if self
            .environment_classes
            .iter()
            .any(|class| class.name() == &*name)
        {
            return Err(BuildError::DuplicateEnvironmentClass {
                name: Box::from(&*name),
            });
        }
        let class = EnvironmentClass::mint(self.id, self.environment_classes.len(), name);
        self.environment_classes.push(class.clone());
        Ok(class)
    }

    /// Starts a release flag with a code default and a last valid UTC day. [`Catalog::expired`]
    /// reports expiry without changing decisions.
    pub fn release_flag<T: FlagValue>(
        &mut self,
        key: &str,
        default: T,
        expiry: Expiry,
    ) -> ReleaseDeclaration<'_, T> {
        ReleaseDeclaration::new(self, key, default, expiry)
    }

    /// Starts a permanent mode flag, such as a permission gate or an
    /// operating mode, with its code default.
    pub fn mode_flag<T: FlagValue>(&mut self, key: &str, default: T) -> ModeDeclaration<'_, T> {
        ModeDeclaration::new(self, key, default)
    }

    /// Starts a permanent kill switch. Choose a [`SafeState`] for missing entries and a
    /// [`StaleRule`] for stale views.
    pub fn kill_switch(
        &mut self,
        key: &str,
        safe_state: SafeState,
        stale_rule: StaleRule,
    ) -> SwitchDeclaration<'_> {
        SwitchDeclaration::new(self, key, safe_state, stale_rule)
    }

    /// Retires a setting inside or outside the prefix. Declared startup fails with
    /// `migration_note` if the setting is present.
    ///
    /// # Errors
    /// Rejects invalid, reused or already retired names and blank or NUL-containing notes.
    pub fn retired(&mut self, name: &str, migration_note: &str) -> Result<(), BuildError> {
        let name = SettingName::new(name).map_err(|cause| BuildError::InvalidRetiredName {
            name: Box::from(name),
            cause,
        })?;
        if migration_note.trim().is_empty() {
            return Err(BuildError::EmptyMigrationNote { name });
        }
        if migration_note.contains('\0') {
            return Err(BuildError::MigrationNoteContainsNul { name });
        }
        if self.retired.contains_key(&name) {
            return Err(BuildError::DuplicateRetiredName { name });
        }
        if self.name_in_use(&name) {
            return Err(BuildError::RetiredNameInUse { name });
        }
        let retired = Retired {
            name: name.clone(),
            migration_note: Arc::from(migration_note),
        };
        self.retired.insert(name, retired);
        Ok(())
    }

    /// Returns the catalog. Every declaration and relationship was validated
    /// as it was stated, and the constructor named a process kind and an
    /// environment class, so nothing is left to refuse.
    pub fn build(self) -> Catalog {
        Catalog::assemble(self)
    }

    fn name_in_use(&self, name: &SettingName) -> bool {
        self.entries.iter().any(|entry| {
            entry.key.setting_name(&self.prefix) == *name
                || entry
                    .requires_settings
                    .iter()
                    .any(|required| required.names.contains(name))
        })
    }
}

impl fmt::Debug for CatalogBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CatalogBuilder")
            .field("prefix", &self.prefix)
            .field("declarations", &self.entries.len())
            .finish_non_exhaustive()
    }
}

fn vocabulary_name(name: &str) -> Result<Arc<str>, KeyError> {
    FlagKey::new(name).map(|_| Arc::from(name))
}
