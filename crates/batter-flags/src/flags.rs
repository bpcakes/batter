use std::{fmt, sync::Arc};

use batter_flags_core::SnapshotView;

use crate::reader::Reader;

/// Shared process reader for HTTP requests, job invocations and periodic runs. Each protected
/// surface captures once. [`low_level::capture_now`](crate::low_level::capture_now) takes an
/// independent reading.
///
/// ```
/// use batter_core::settings::SettingsSource;
/// use batter_flags::{
///     declared,
///     core::{CatalogBuilder, CivilDate, SettingsPrefix},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, hosted) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let catalog = catalog.build();
///
/// let source = SettingsSource::from_pairs([])?;
/// let flags = declared::resolve(catalog, &source, serving, hosted, CivilDate::new(2026, 11, 5)?)?
///     .into_flags();
///
/// let for_the_http_gate = flags.clone();
/// let for_the_worker = flags.clone();
/// # let _ = (for_the_http_gate, for_the_worker);
/// # Ok(())
/// # }
/// ```
///
/// ```compile_fail,E0624
/// # use batter_flags::Flags;
/// # fn flags() -> Flags { unimplemented!() }
/// let _view = flags().capture();
/// ```
#[derive(Clone)]
pub struct Flags {
    reader: Arc<Reader>,
}

impl Flags {
    #[cfg(feature = "postgres")]
    pub(crate) fn shared(reader: Arc<Reader>) -> Self {
        Self { reader }
    }

    pub(crate) fn new(reader: Reader) -> Self {
        Self {
            reader: Arc::new(reader),
        }
    }

    pub(crate) fn capture(&self) -> SnapshotView {
        self.reader.capture()
    }

    #[cfg_attr(
        not(feature = "runledger"),
        allow(
            dead_code,
            reason = "only the job surface, behind `runledger`, defers ungated work"
        )
    )]
    pub(crate) fn capture_for_work(&self) -> crate::reader::WorkCapture {
        self.reader.capture_for_work()
    }
}

impl fmt::Debug for Flags {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Flags")
            .field("process_kind", self.reader.base().process_kind())
            .finish_non_exhaustive()
    }
}

pub(crate) mod gate;

#[cfg(test)]
mod tests;
