//! Resolves typed flags and switches from the complete settings capture. Retired settings and
//! unknown names under the flag prefix fail startup. Diagnostics omit values.
//!
//! ```
//! use batter_core::settings::SettingsSource;
//! use batter_flags::{
//!     declared,
//!     core::{CatalogBuilder, CivilDate, Expiry, SafeState, SettingsPrefix, StaleRule, Toggle},
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let (mut catalog, serving, hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
//! let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
//! let new_checkout = catalog.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
//! catalog.kill_switch("checkout_halt", SafeState::Released, StaleRule::HoldLastKnown).declare()?;
//! let catalog = catalog.build();
//!
//! let source = SettingsSource::from_pairs([("FLAG_NEW_CHECKOUT".into(), "On".into())])?;
//! let today = CivilDate::new(2026, 11, 5)?;
//! let resolved = declared::resolve(catalog, &source, serving, hosted, today)?;
//!
//! let decision = resolved.startup_view().evaluate(&new_checkout);
//! assert_eq!(decision.value(), Toggle::On);
//!
//! let flags = resolved.into_flags();
//! # let _ = flags;
//! # Ok(())
//! # }
//! ```
//!
//! ```compile_fail,E0277
//! use batter_core::settings::SecretString;
//! use batter_flags::core::{CatalogBuilder, SettingsPrefix};
//!
//! let (mut catalog, _serving, _hosted) =
//!     CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
//! let _flag = catalog.mode_flag("api_key", SecretString::new("x")).declare();
//! ```

mod applicability;
mod error;
mod plan;
mod read;

use std::fmt;

use batter_core::settings::{SettingsSelection, SettingsSource};
use batter_flags_core::{
    Catalog, CivilDate, Decision, EnvironmentClass, Flag, ProcessKind, Revision, SettingName,
    low_level::{Base, BaseBuilder},
};

pub(crate) use self::applicability::{Applicability, Process};
pub use self::error::{DeclaredError, ValueProblem};
use self::plan::Plan;
use crate::{flags::Flags, reader::Reader, report::StartupReport};

/// Resolves the owned catalog for `kind` and `class` from complete settings. No clock or
/// environment reads occur. `today` affects only the expiry warning.
///
/// # Errors
/// Returns the first [`DeclaredError`] for the supplied identities, settings or invariants.
///
/// ```
/// use batter_core::settings::SettingsSource;
/// use batter_flags::{declared::{self, DeclaredError}, core::{CatalogBuilder, CivilDate, Expiry, SettingsPrefix, Toggle}};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// catalog.release_flag("new_checkout", Toggle::Off, Expiry::on(CivilDate::new(2027, 3, 31)?)).declare()?;
/// let catalog = catalog.build();
///
/// let source = SettingsSource::from_pairs([("FLAG_NEW_CHECKOUT".into(), "1".into())])?;
/// let error = declared::resolve(catalog, &source, serving, hosted, CivilDate::new(2026, 11, 5)?)
///     .unwrap_err();
/// assert!(matches!(error, DeclaredError::InvalidValue { .. }));
/// assert_eq!(
///     error.to_string(),
///     "setting FLAG_NEW_CHECKOUT for flag `new_checkout` is not a toggle value (true, false, on or off)",
/// );
/// # Ok(())
/// # }
/// ```
pub fn resolve(
    catalog: Catalog,
    source: &SettingsSource,
    kind: ProcessKind,
    class: EnvironmentClass,
    today: CivilDate,
) -> Result<Resolved, DeclaredError> {
    // A narrowed source can make configured flags silently resolve to defaults.
    match source.selection() {
        SettingsSelection::Captured => {}
        SettingsSelection::Selected => return Err(DeclaredError::NarrowedSource),
    }
    if !catalog.environment_classes().contains(&class) {
        return Err(DeclaredError::ForeignClass {
            class: class.name().to_owned(),
        });
    }
    if !catalog.process_kinds().contains(&kind) {
        return Err(DeclaredError::ForeignKind {
            kind: kind.name().to_owned(),
        });
    }
    let mut builder = BaseBuilder::new(catalog, kind).map_err(DeclaredError::Inconsistent)?;
    let process = Process {
        kind: builder.process_kind(),
        class: &class,
    };
    let plan = Plan::read(builder.catalog(), process, source)?;
    plan.apply(&mut builder)?;
    let base = builder.finish();
    warn_expired(base.catalog(), today);
    Ok(Resolved { base, class })
}

fn warn_expired(catalog: &Catalog, today: CivilDate) {
    let expired: Vec<&str> = catalog
        .expired(today)
        .map(|declared| declared.key().as_str())
        .collect();
    if !expired.is_empty() {
        expired_event(&expired.join(","), expired.len(), today);
    }
}

fn expired_event(keys: &str, count: usize, today: CivilDate) {
    tracing::event!(
        name: "flags.expired",
        target: "batter::flags",
        tracing::Level::WARN,
        batter.flags.expired = keys,
        batter.flags.expired.count = count,
        batter.flags.today = %today,
        "release flags are past their expiry and should be removed",
    );
}

/// One catalog’s settings, revisions and report before mode selection. Borrow a
/// [`startup_view`](Self::startup_view) for startup or consume the resolution to select a mode.
///
/// ```compile_fail,E0382
/// # use batter_flags::declared::Resolved;
/// # fn resolved() -> Resolved { unimplemented!() }
/// let resolved = resolved();
/// let _flags = resolved.into_flags();
/// let _again = resolved.into_flags();
/// ```
#[must_use = "resolved flags do nothing until `into_flags` consumes them"]
pub struct Resolved {
    base: Base,
    class: EnvironmentClass,
}

impl Resolved {
    /// Digests resolved variants in key order. Unowned flags contribute their code defaults and
    /// unowned switches contribute their safe states.
    pub fn revision(&self) -> Revision {
        self.base.revision()
    }

    /// The same revision over the declarations every process kind owns, the
    /// one set every kind resolves: comparing it across kinds shows whether the
    /// fleet agrees on shared flags.
    pub fn shared_revision(&self) -> Revision {
        self.base.shared_revision()
    }

    /// The catalog this was resolved from.
    pub fn catalog(&self) -> &Catalog {
        self.base.catalog()
    }

    /// Lists declared and retired setting names in name order so the application can recognize
    /// them under its reserved prefixes.
    pub fn setting_names(&self) -> Vec<SettingName> {
        let catalog = self.base.catalog();
        let mut names: Vec<SettingName> = catalog
            .declarations()
            .map(|declared| declared.setting_name())
            .chain(
                catalog
                    .retired()
                    .iter()
                    .map(|retired| retired.name().clone()),
            )
            .collect();
        names.sort();
        names
    }

    /// What this process resolved, without any setting's text: each key's
    /// variant and where it came from (a setting, a setting that is absent where
    /// one may be presented, or no setting allowed here), and both revisions.
    pub fn report(&self) -> StartupReport {
        StartupReport::of(&self.base, &self.class)
    }

    /// Borrows the resolved release and mode flags for startup. The view cannot outlive
    /// consumption of this resolution.
    ///
    /// ```compile_fail,E0505
    /// # use batter_flags::declared::Resolved;
    /// # fn resolved() -> Resolved { unimplemented!() }
    /// let resolved = resolved();
    /// let startup = resolved.startup_view();
    /// let _flags = resolved.into_flags();
    /// let _ = &startup;
    /// ```
    pub fn startup_view(&self) -> StartupView<'_> {
        StartupView { base: &self.base }
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn into_parts(self) -> (Base, EnvironmentClass) {
        (self.base, self.class)
    }

    /// Enters declared mode: the resolved values are what the process serves
    /// until it restarts.
    pub fn into_flags(self) -> Flags {
        Flags::new(Reader::declared(self.base))
    }
}

impl fmt::Debug for Resolved {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Resolved")
            .field("process_kind", &self.base.process_kind())
            .field("environment_class", &self.class)
            .field("revision", &self.base.revision())
            .finish_non_exhaustive()
    }
}

/// Startup decisions always report `Source::Declared`. Only release and mode flags are
/// available. Switch gates and pinning require a serving mode.
///
/// ```compile_fail,E0599
/// # use batter_flags::{declared::Resolved, core::KillSwitch};
/// # fn resolved() -> Resolved { unimplemented!() }
/// # fn halt() -> KillSwitch { unimplemented!() }
/// let resolved = resolved();
/// let _ = resolved.startup_view().switch(&halt());
/// ```
///
/// ```compile_fail,E0599
/// # use batter_flags::{declared::Resolved, core::{ReleaseFlag, Toggle}};
/// # fn resolved() -> Resolved { unimplemented!() }
/// # fn flag() -> ReleaseFlag<Toggle> { unimplemented!() }
/// let resolved = resolved();
/// let _ = resolved.startup_view().pin(&flag());
/// ```
pub struct StartupView<'r> {
    base: &'r Base,
}

impl StartupView<'_> {
    /// Emits one evaluation event. An unowned or foreign handle returns its code default with
    /// reason `error`.
    pub fn evaluate<F: Flag>(&self, flag: &F) -> Decision<F::Value> {
        self.base.declared_view().evaluate(flag)
    }
}

impl fmt::Debug for StartupView<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartupView")
            .field("revision", &self.base.revision())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
