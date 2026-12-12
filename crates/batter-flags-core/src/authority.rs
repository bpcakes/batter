use crate::{
    digest::SnapshotDigest,
    snapshot::{Provenance, Snapshot, SnapshotRejection},
    version::Version,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Authority(Standing);

/// Publication evidence for diagnostics. Only a [`Publisher`](crate::low_level::Publisher) can
/// advance it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Standing {
    /// Nothing has been published.
    Unpublished,
    /// The last-good file was published; the control plane has not been.
    Persisted {
        /// The file's version.
        version: Version,
    },
    /// A control-plane snapshot was applied.
    ControlPlane {
        /// The applied version.
        version: Version,
        /// The digest of the candidate as read at that version.
        digest: SnapshotDigest,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "a transition says whether to publish and whether to renew freshness"]
pub(crate) enum Transition {
    Apply(Authority),
    Confirm,
    Refuse(Refusal),
}

/// Why a snapshot was not published or confirmed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The read is below the applied control-plane version.
    Regressed {
        /// The applied version.
        applied: Version,
        /// The version just read.
        observed: Version,
    },
    /// The read is at the applied version with another digest: the control
    /// plane's content changed without its version moving.
    DigestDrift {
        /// The version both reads carry.
        version: Version,
    },
    /// A file was offered after startup. Only
    /// [`Publisher::restore`](crate::low_level::Publisher::restore) can publish a file, and
    /// only as the first snapshot.
    FileAfterPublication,
    /// The candidate was structurally corrupt, so it never became a snapshot to
    /// judge. A [`Publisher`](crate::low_level::Publisher) records it as the
    /// latest refusal, before or after the first publication.
    Rejected(SnapshotRejection),
}

impl Authority {
    pub(crate) const fn unpublished() -> Self {
        Self(Standing::Unpublished)
    }

    pub(crate) fn standing(&self) -> Standing {
        self.0
    }

    pub(crate) fn first(snapshot: &Snapshot) -> Self {
        let version = snapshot.version();
        Self(match snapshot.provenance() {
            Provenance::LastGoodFile => Standing::Persisted { version },
            Provenance::ControlPlane => Standing::ControlPlane {
                version,
                digest: snapshot.digest(),
            },
        })
    }

    pub(crate) fn consider(&self, snapshot: &Snapshot) -> Transition {
        let (version, digest) = (snapshot.version(), snapshot.digest());
        match (self.0, snapshot.provenance()) {
            (Standing::Unpublished, _) => Transition::Apply(Self::first(snapshot)),
            (_, Provenance::LastGoodFile) => Transition::Refuse(Refusal::FileAfterPublication),
            (Standing::Persisted { .. }, Provenance::ControlPlane) => {
                Transition::Apply(Self(Standing::ControlPlane { version, digest }))
            }
            (
                Standing::ControlPlane {
                    version: applied,
                    digest: applied_digest,
                },
                Provenance::ControlPlane,
            ) => {
                if version < applied {
                    Transition::Refuse(Refusal::Regressed {
                        applied,
                        observed: version,
                    })
                } else if version > applied {
                    Transition::Apply(Self(Standing::ControlPlane { version, digest }))
                } else if digest == applied_digest {
                    Transition::Confirm
                } else {
                    Transition::Refuse(Refusal::DigestDrift { version })
                }
            }
        }
    }
}
