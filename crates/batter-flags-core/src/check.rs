use crate::{
    Catalog,
    base::{Base, BaseBuilder, BaseInner},
    decision::ErrorCause,
    handle::{Flag, Handle, KillSwitch},
    vocabulary::ProcessKind,
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Reach {
    Owner,
    OwnerOrPinner,
}

/// Why a base cannot answer for a handle.
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, SafeState, SettingsPrefix, StaleRule,
///     low_level::{BaseBuilder, HandleRefusal},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let worker = catalog.process_kind("worker")?;
/// let halt = catalog
///     .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .owned_only_by(&serving)
///     .declare()?;
/// let base = BaseBuilder::new(catalog.build(), worker)?.finish();
///
/// assert_eq!(base.check_switch(&halt), Err(HandleRefusal::NotOwned));
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HandleRefusal {
    /// The handle belongs to another catalog.
    #[error("the handle belongs to another catalog")]
    ForeignCatalog,
    /// This base's process kind does not own the declaration.
    #[error("this process kind does not own the declaration")]
    NotOwned,
}

impl HandleRefusal {
    pub(crate) fn cause(self) -> ErrorCause {
        match self {
            Self::ForeignCatalog => ErrorCause::ForeignCatalog,
            Self::NotOwned => ErrorCause::NotOwned,
        }
    }
}

pub(crate) fn refusal(
    (catalog, kind): (&Catalog, &ProcessKind),
    handle: &Handle,
    reach: Reach,
) -> Option<HandleRefusal> {
    if handle.catalog() != catalog.id {
        return Some(HandleRefusal::ForeignCatalog);
    }
    let entry = &catalog.entries[handle.index()];
    let reaches = entry.owners.contains(kind)
        || (reach == Reach::OwnerOrPinner && entry.pinned_by.contains(kind));
    if reaches {
        None
    } else {
        Some(HandleRefusal::NotOwned)
    }
}

fn owned(scope: (&Catalog, &ProcessKind), handle: &Handle) -> Result<(), HandleRefusal> {
    refusal(scope, handle, Reach::Owner).map_or(Ok(()), Err)
}

impl BaseInner {
    pub(crate) fn refusal(&self, handle: &Handle, reach: Reach) -> Option<HandleRefusal> {
        refusal((&self.catalog, &self.kind), handle, reach)
    }
}

impl Base {
    /// Checks catalog identity and live evaluation rights without emitting an event.
    ///
    /// # Errors
    /// Returns [`HandleRefusal::ForeignCatalog`] or [`HandleRefusal::NotOwned`].
    pub fn check_flag<F: Flag>(&self, flag: &F) -> Result<(), HandleRefusal> {
        owned((&self.inner.catalog, &self.inner.kind), flag.handle())
    }

    /// Checks switch access under the same rules as [`check_flag`](Self::check_flag).
    ///
    /// # Errors
    /// Returns [`HandleRefusal::ForeignCatalog`] or [`HandleRefusal::NotOwned`].
    pub fn check_switch(&self, switch: &KillSwitch) -> Result<(), HandleRefusal> {
        owned((&self.inner.catalog, &self.inner.kind), switch.handle())
    }
}

impl BaseBuilder {
    /// Applies [`Base::check_flag`] before the base is finished, including the catalog identity
    /// check that a key lookup would miss.
    ///
    /// # Errors
    /// Returns [`HandleRefusal::ForeignCatalog`] or [`HandleRefusal::NotOwned`].
    pub fn check_flag<F: Flag>(&self, flag: &F) -> Result<(), HandleRefusal> {
        owned((self.catalog(), self.process_kind()), flag.handle())
    }

    /// [`Base::check_switch`], before the base is finished.
    ///
    /// # Errors
    ///
    /// [`HandleRefusal::ForeignCatalog`] and [`HandleRefusal::NotOwned`].
    pub fn check_switch(&self, switch: &KillSwitch) -> Result<(), HandleRefusal> {
        owned((self.catalog(), self.process_kind()), switch.handle())
    }
}
