use super::{BaseBuilder, BaseError};
use crate::{declaration::Kind, key::FlagKey};

impl BaseBuilder {
    fn replayable(&self, key: &FlagKey) -> Result<usize, BaseError> {
        let index = self.locate(key)?;
        let entry = &self.catalog.entries[index];
        if entry.kind == Kind::Switch {
            return Err(BaseError::WrongKind);
        }
        if !entry.owners.contains(&self.kind) && !entry.pinned_by.contains(&self.kind) {
            return Err(BaseError::NotOwned);
        }
        Ok(index)
    }

    /// Marks required settings as missing or empty for an owner or pin reader. The process
    /// holds published entries for this variant and refuses its pins.
    ///
    /// # Errors
    /// Rejects unknown or ineligible flags and variants without declared requirements.
    pub fn settings_absent(&mut self, key: &FlagKey, variant: &str) -> Result<(), BaseError> {
        let index = self.replayable(key)?;
        let entry = &self.catalog.entries[index];
        let declared = entry
            .variants
            .iter()
            .copied()
            .find(|declared| *declared == variant)
            .ok_or(BaseError::UndeclaredVariant)?;
        if !entry
            .requires_settings
            .iter()
            .any(|required| required.variant == declared)
        {
            return Err(BaseError::NoRequiredSettings);
        }
        let absent = &mut self.settings_absent[index];
        if !absent.contains(&declared) {
            absent.push(declared);
        }
        Ok(())
    }

    /// Restricts this process to the code default outside a flag’s `only_in` class. Replay
    /// rejects pins for other variants. Repeated calls have no effect.
    ///
    /// # Errors
    /// Rejects unknown, unrestricted or ineligible flags and kill switches.
    ///
    /// ```
    /// use batter_flags_core::{
    ///     CatalogBuilder, CivilDate, Expiry, Flag, SettingsPrefix, Toggle, low_level::BaseBuilder,
    /// };
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let (mut catalog, serving, _hosted) =
    ///     CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
    /// let development = catalog.environment_class("development")?;
    /// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
    /// let preview = catalog
    ///     .release_flag("preview", Toggle::Off, expiry)
    ///     .only_in(&development)
    ///     .declare()?;
    ///
    /// let mut base = BaseBuilder::new(catalog.build(), serving)?;
    /// base.outside_class(preview.key())?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn outside_class(&mut self, key: &FlagKey) -> Result<(), BaseError> {
        let index = self.replayable(key)?;
        if self.catalog.entries[index].only_in.is_none() {
            return Err(BaseError::NotRestricted);
        }
        self.outside_class[index] = true;
        Ok(())
    }
}
