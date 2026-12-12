//! Independent snapshot access outside protected work. A capture can differ from the view that
//! admitted an invocation. Protected surfaces always capture their own view.

use batter_flags_core::SnapshotView;

use crate::flags::Flags;

/// Takes an independent frozen view without I/O or an evaluation event. Use the admitting view
/// when decisions must agree with the gate. Use `TestFlags` for fixtures.
///
/// ```
/// use batter_core::settings::SettingsSource;
/// use batter_flags::{
///     declared, low_level,
///     core::{CatalogBuilder, CivilDate, Expiry, SettingsPrefix, Source, Toggle},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
/// let new_checkout = catalog.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
/// let catalog = catalog.build();
///
/// let source = SettingsSource::from_pairs([("FLAG_NEW_CHECKOUT".into(), "on".into())])?;
/// let flags = declared::resolve(catalog, &source, serving, hosted, CivilDate::new(2026, 11, 5)?)?
///     .into_flags();
///
/// let view = low_level::capture_now(&flags);
/// let decision = view.evaluate(&new_checkout);
/// assert_eq!(decision.value(), Toggle::On);
/// assert!(matches!(decision.source(), Source::Declared { .. }));
/// # Ok(())
/// # }
/// ```
pub fn capture_now(flags: &Flags) -> SnapshotView {
    flags.capture()
}
