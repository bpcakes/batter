//! Typed flags and kill switches with clock-free snapshot evaluation and pin replay. The
//! `serde` feature adds manifest and snapshot serialization. Every public enum is exhaustive.
//!
//! ```
//! use batter_flags_core::{
//!     CatalogBuilder, CivilDate, Expiry, SafeState, SettingsPrefix, StaleRule, Toggle,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let (mut builder, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
//! let halt = builder
//!     .kill_switch("checkout_halt", SafeState::Released, StaleRule::HoldLastKnown)
//!     .declare()?;
//! let _new_checkout = builder
//!     .release_flag("new_checkout", Toggle::Off, Expiry::on(CivilDate::new(2027, 3, 31)?))
//!     .owned_only_by(&serving)
//!     .governed_by(&halt)
//!     .declare()?;
//! let catalog = builder.build();
//! assert_eq!(catalog.declarations().count(), 2);
//! # Ok(())
//! # }
//! ```
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod authority;
mod base;
mod builder;
mod candidate;
mod catalog;
mod check;
mod date;
mod decision;
mod declaration;
mod digest;
mod encoding;
mod error;
mod events;
mod handle;
mod invariants;
mod key;
pub mod low_level;
#[cfg(feature = "serde")]
mod manifest;
mod pin;
mod published;
#[cfg(feature = "serde")]
mod serde_support;
mod snapshot;
mod value;
mod version;
mod view;
mod vocabulary;

pub use builder::{
    Assigned, CatalogBuilder, Everyone, ModeDeclaration, ReleaseDeclaration, Restricted,
    SwitchDeclaration, Unassigned,
};
pub use catalog::{Catalog, Retired};
pub use date::{CivilDate, CivilDateError, Expiry};
pub use decision::{
    Decision, ErrorCause, Freshness, KillSwitchKey, Layer, PrePublication, Reason, Source,
    SwitchState,
};
pub use declaration::{
    Absence, Declared, FlipDiscipline, Invariant, InvariantRule, Kind, Owners, SafeState, StaleRule,
};
#[cfg(feature = "serde")]
pub use digest::ManifestDigest;
pub use digest::{
    CatalogDigest, DeclarationFingerprint, DigestParseError, Revision, SnapshotDigest,
};
pub use error::{BuildError, ForeignKind};
pub use handle::{Flag, KillSwitch, ModeFlag, ReleaseFlag};
pub use invariants::FlagStanding;
pub use key::{
    FlagKey, KeyError, MAX_KEY_LENGTH, MAX_PREFIX_LENGTH, MAX_SETTING_NAME_LENGTH, PrefixError,
    SettingName, SettingNameError, SettingsPrefix,
};
#[cfg(feature = "serde")]
pub use manifest::{
    InvariantHold, InvariantJudgement, Manifest, ManifestEntry, ManifestInvariant, ManifestOwners,
    ManifestRequiredSettings, ManifestRetired,
};
pub use pin::{
    PinOrigin, PinRefusal, PinRejection, Pinnable, Pinned, PinnedResolution, Unpinnable,
};
pub use value::{FlagValue, Toggle, ValueType, VariantsError};
pub use version::Version;
pub use view::SnapshotView;
pub use vocabulary::{EnvironmentClass, ProcessKind};
