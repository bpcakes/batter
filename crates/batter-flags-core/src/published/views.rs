use super::{Published, Record};
use crate::{
    decision::{Freshness, PrePublication},
    snapshot::Provenance,
    view::{SnapshotView, ViewError},
};

impl crate::base::Base {
    /// Builds a view from the record’s source. `recent` evaluates freshness against that
    /// record’s age origin.
    ///
    /// # Errors
    /// Returns [`ViewError::ForeignSnapshot`] for another base’s record.
    pub fn published_view<C: Clone>(
        &self,
        published: &Published<C>,
        recent: impl FnOnce(&C) -> bool,
    ) -> Result<SnapshotView, ViewError> {
        let freshness = published.freshness(recent);
        match published.snapshot.provenance() {
            Provenance::ControlPlane => self.control_plane_view(&published.snapshot, freshness),
            Provenance::LastGoodFile => self.persisted_file_view(&published.snapshot, freshness),
        }
    }

    /// Before publication, uses `pre_publication` and ages the view from registration.
    /// Afterwards, delegates to [`published_view`](Self::published_view).
    ///
    /// # Errors
    /// Returns [`ViewError::ForeignSnapshot`] for another base’s record.
    pub fn record_view<C: Clone>(
        &self,
        record: &Record<C>,
        pre_publication: PrePublication,
        recent: impl FnOnce(&C) -> bool,
    ) -> Result<SnapshotView, ViewError> {
        match record {
            Record::Unpublished(unpublished) => Ok(self.not_loaded_view(
                pre_publication,
                if recent(&unpublished.registered) {
                    Freshness::Fresh
                } else {
                    Freshness::Stale
                },
            )),
            Record::Published(published) => self.published_view(published, recent),
        }
    }
}
