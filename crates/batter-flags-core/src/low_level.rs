//! Manual publication and evaluation. Callers must attest source and freshness, and carry prior
//! switch states for standalone snapshots. Protected gates capture their own views. Use
//! `TestFlags` for injection.
//!
//! ```
//! use batter_flags_core::{
//!     CatalogBuilder, CivilDate, Expiry, Flag, PrePublication, Reason, SettingsPrefix, Toggle,
//!     Version,
//!     low_level::{BaseBuilder, Candidate, CandidateRow, Disposition, Publisher},
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
//! let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
//! let new_checkout = catalog.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
//! let base = BaseBuilder::new(catalog.build(), serving)?.finish();
//!
//! // Ticks stand in for a monotonic instant.
//! let mut publisher = Publisher::new(&base.validation_scope(), 0_u64);
//! let candidate = Candidate::new(&base.validation_scope(), Version::new(7))
//!     .row(CandidateRow::flag(&new_checkout, Toggle::On, Version::new(7)));
//! assert_eq!(publisher.judge(candidate).publish(10), Disposition::Applied);
//!
//! let view = base.record_view(publisher.record(), PrePublication::Unready, |at| 20 - at <= 60)?;
//! let decision = view.evaluate(&new_checkout);
//! assert_eq!(decision.value(), Toggle::On);
//! assert_eq!(decision.reason(), Reason::Static);
//! # Ok(())
//! # }
//! ```

pub use crate::{
    authority::{Refusal, Standing},
    base::{Base, BaseBuilder, BaseError, Resolution, ResolutionSource},
    candidate::{Candidate, CandidateRow},
    check::HandleRefusal,
    encoding::{DecodedState, decode_state},
    published::{Disposition, Judged, Published, Publisher, Record, Restored, Unpublished},
    snapshot::{
        CarriedSwitch, ForeignSnapshot, HoldCause, Provenance, Snapshot, SnapshotRejection,
        ValidationScope,
    },
    view::{GateReading, ViewError, gate_switch},
};
