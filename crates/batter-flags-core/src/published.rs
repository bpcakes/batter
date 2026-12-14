use std::{fmt, sync::Arc};

use crate::{
    authority::{Authority, Refusal, Standing, Transition},
    base::BaseInner,
    candidate::{Candidate, CandidateRow},
    decision::Freshness,
    snapshot::{Provenance, Snapshot, SnapshotRejection, ValidationScope},
    version::Version,
};

mod views;

/// Sole owner of publication changes. Readers share immutable [`Record`] values and cannot
/// advance a stale copy.
///
/// ```compile_fail,E0599
/// fn twice(publisher: batter_flags_core::low_level::Publisher<u64>) {
///     let _copy = publisher.clone();
/// }
/// ```
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, Freshness, PrePublication, SafeState, SettingsPrefix, StaleRule,
///     SwitchState, Version,
///     low_level::{BaseBuilder, Candidate, CandidateRow, Disposition, Publisher, Record},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let halt = catalog
///     .kill_switch("checkout_halt", SafeState::Released, StaleRule::HoldLastKnown)
///     .declare()?;
/// let base = BaseBuilder::new(catalog.build(), serving)?.finish();
/// let scope = base.validation_scope();
///
/// // In production, use a monotonic clock for freshness.
/// let mut publisher = Publisher::new(&scope, 0_u64);
/// let engaged = Candidate::new(&scope, Version::new(5))
///     .row(CandidateRow::switch(&halt, SwitchState::Engaged, Version::new(5)));
/// assert_eq!(publisher.judge(engaged).publish(100), Disposition::Applied);
///
/// // An unreadable switch row must never release an engaged switch.
/// let held = Candidate::new(&scope, Version::new(6)).row(CandidateRow::new(
///     "checkout_halt", "switch", "switch", Version::new(6), r#"{"encoding":9}"#,
/// ));
/// assert_eq!(publisher.judge(held).publish(130), Disposition::Applied);
///
/// let regressed = Candidate::new(&scope, Version::new(4));
/// assert!(matches!(publisher.judge(regressed).publish(140), Disposition::Refused(_)));
///
/// let view = base.record_view(publisher.record(), PrePublication::Unready, |at| 150 - at <= 60)?;
/// assert_eq!(view.freshness(), Freshness::Fresh);
/// assert_eq!(view.switch(&halt).value(), SwitchState::Engaged);
/// assert!(matches!(publisher.record(), Record::Published(_)));
/// # Ok(())
/// # }
/// ```
pub struct Publisher<C> {
    record: Record<C>,
}

/// Current publication or the state before first publication. Cloning shares the record without
/// granting the [`Publisher`]’s authority.
#[derive(Clone, Debug)]
pub enum Record<C> {
    /// Nothing is published; views serve the declared base.
    Unpublished(Unpublished<C>),
    /// A snapshot is published.
    Published(Published<C>),
}

/// A record before its first publication.
#[derive(Clone, Debug)]
pub struct Unpublished<C> {
    scope: ValidationScope,
    registered: C,
    refusal: Option<Refusal>,
}

/// The snapshot served by a [`Publisher`] and the evidence for its age. A regressed, drifted or
/// misplaced snapshot cannot replace or renew it.
#[derive(Clone, Debug)]
pub struct Published<C> {
    snapshot: Arc<Snapshot>,
    authority: Authority,
    age_origin: C,
    refusal: Option<Refusal>,
}

/// What a read did to the record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    /// The snapshot was published.
    Applied,
    /// The snapshot already served was confirmed again.
    Confirmed,
    /// Nothing changed but the recorded refusal.
    Refused(Refusal),
}

/// What restoring the last-good file did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "a restore says whether the file was published"]
pub enum Restored {
    /// The file's snapshot is the first publication.
    Published,
    /// The file's entries were structurally corrupt, so nothing is published
    /// and the record keeps the refusal.
    Rejected(SnapshotRejection),
}

/// A read judged under exclusive access to the publisher. Dropping it before
/// [`publish`](Self::publish) leaves the served record unchanged.
#[must_use = "a judged read changes nothing until it is published"]
pub struct Judged<'p, C> {
    publisher: &'p mut Publisher<C>,
    verdict: Verdict<C>,
}

enum Verdict<C> {
    Refuse(Refusal),
    Apply(Arc<Snapshot>, Authority),
    Confirm(Published<C>),
}

impl<C: Clone> Publisher<C> {
    /// Starts without a publication. Age counts from `registered` until the first store
    /// publication, including while serving a restored file.
    pub fn new(scope: &ValidationScope, registered: C) -> Self {
        Self {
            record: Record::Unpublished(Unpublished {
                scope: scope.clone(),
                registered,
                refusal: None,
            }),
        }
    }

    /// Restores the startup file as the first publication. Its age starts at `registered`
    /// because the file confirms no store read. Subsequent file candidates are refused.
    pub fn restore(
        scope: &ValidationScope,
        registered: C,
        version: Version,
        rows: impl IntoIterator<Item = CandidateRow>,
    ) -> (Self, Restored) {
        let candidate = Candidate::from_last_good_file(scope, version).rows(rows);
        let (record, restored) = match Snapshot::validate(candidate) {
            Ok(snapshot) => (
                Record::Published(Published::first(Arc::new(snapshot), registered)),
                Restored::Published,
            ),
            Err(rejection) => (
                Record::Unpublished(Unpublished {
                    scope: scope.clone(),
                    registered,
                    refusal: Some(Refusal::Rejected(rejection)),
                }),
                Restored::Rejected(rejection),
            ),
        };
        (Self { record }, restored)
    }

    /// Checks scope, provenance and version against the served record, carrying the current
    /// switch states into validation. Only [`Judged::publish`] changes the record.
    pub fn judge(&mut self, mut candidate: Candidate) -> Judged<'_, C> {
        let verdict = if !self.record.belongs_to(&candidate.base) {
            Verdict::Refuse(Refusal::Rejected(SnapshotRejection::ForeignScope))
        } else if candidate.provenance == Provenance::LastGoodFile {
            Verdict::Refuse(Refusal::FileAfterPublication)
        } else if let Some(refusal) = self.regression(&candidate) {
            Verdict::Refuse(refusal)
        } else {
            match &self.record {
                Record::Unpublished(_) => candidate.carry_nothing(),
                Record::Published(published) => candidate.carry_from(&published.snapshot),
            }
            match Snapshot::validate(candidate) {
                Ok(snapshot) => match &self.record {
                    Record::Unpublished(_) => {
                        let authority = Authority::first(&snapshot);
                        Verdict::Apply(Arc::new(snapshot), authority)
                    }
                    Record::Published(published) => match published.authority.consider(&snapshot) {
                        Transition::Apply(authority) => {
                            Verdict::Apply(Arc::new(snapshot), authority)
                        }
                        Transition::Confirm => Verdict::Confirm(published.clone()),
                        Transition::Refuse(refusal) => Verdict::Refuse(refusal),
                    },
                },
                Err(rejection) => Verdict::Refuse(Refusal::Rejected(rejection)),
            }
        };
        Judged {
            publisher: self,
            verdict,
        }
    }

    /// The record readers serve now.
    pub fn record(&self) -> &Record<C> {
        &self.record
    }

    fn regression(&self, candidate: &Candidate) -> Option<Refusal> {
        let Record::Published(published) = &self.record else {
            return None;
        };
        let observed = candidate.version;
        match published.authority.standing() {
            Standing::ControlPlane {
                version: applied, ..
            } if observed < applied => Some(Refusal::Regressed { applied, observed }),
            Standing::Unpublished | Standing::Persisted { .. } | Standing::ControlPlane { .. } => {
                None
            }
        }
    }
}

impl<C: Clone> Judged<'_, C> {
    /// Applies a snapshot or confirms the current one, renewing its age from `at` and clearing
    /// any earlier refusal. A refusal records the reason without changing the snapshot or its
    /// age.
    pub fn publish(self, at: C) -> Disposition {
        let Self { publisher, verdict } = self;
        let (record, disposition) = match (&publisher.record, verdict) {
            (Record::Unpublished(unpublished), Verdict::Refuse(refusal)) => (
                Record::Unpublished(Unpublished {
                    refusal: Some(refusal),
                    ..unpublished.clone()
                }),
                Disposition::Refused(refusal),
            ),
            (_, Verdict::Apply(snapshot, authority)) => (
                Record::Published(Published {
                    snapshot,
                    authority,
                    age_origin: at,
                    refusal: None,
                }),
                Disposition::Applied,
            ),
            (_, Verdict::Confirm(prior)) => (
                Record::Published(Published {
                    age_origin: at,
                    refusal: None,
                    ..prior
                }),
                Disposition::Confirmed,
            ),
            (Record::Published(published), Verdict::Refuse(refusal)) => (
                Record::Published(published.refused(refusal)),
                Disposition::Refused(refusal),
            ),
        };
        publisher.record = record;
        disposition
    }
}

impl<C> Record<C> {
    fn belongs_to(&self, base: &Arc<BaseInner>) -> bool {
        let owner = match self {
            Self::Unpublished(unpublished) => &unpublished.scope.base,
            Self::Published(published) => &published.snapshot.base,
        };
        Arc::ptr_eq(owner, base)
    }

    /// What the record stands on.
    pub fn standing(&self) -> Standing {
        match self {
            Self::Unpublished(_) => Authority::unpublished().standing(),
            Self::Published(published) => published.authority.standing(),
        }
    }

    /// The snapshot served, once one is published.
    pub fn snapshot(&self) -> Option<&Arc<Snapshot>> {
        match self {
            Self::Unpublished(_) => None,
            Self::Published(published) => Some(&published.snapshot),
        }
    }

    /// The evidence age is counted from: registration until something is
    /// published, then the record's own age origin.
    pub fn age_origin(&self) -> &C {
        match self {
            Self::Unpublished(unpublished) => &unpublished.registered,
            Self::Published(published) => &published.age_origin,
        }
    }

    /// Why the latest read was refused, until a read applies or confirms.
    pub fn last_refusal(&self) -> Option<Refusal> {
        match self {
            Self::Unpublished(unpublished) => unpublished.refusal,
            Self::Published(published) => published.refusal,
        }
    }

    /// Whether the record is fresh, judged by `recent` over its age origin.
    pub fn freshness(&self, recent: impl FnOnce(&C) -> bool) -> Freshness {
        if recent(self.age_origin()) {
            Freshness::Fresh
        } else {
            Freshness::Stale
        }
    }
}

impl<C> Unpublished<C> {
    /// Where age counts from: the moment the publisher was made.
    pub fn registered(&self) -> &C {
        &self.registered
    }

    /// Why the latest read was refused, if one was.
    pub fn last_refusal(&self) -> Option<Refusal> {
        self.refusal
    }
}

impl<C: Clone> Published<C> {
    pub(crate) fn first(snapshot: Arc<Snapshot>, at: C) -> Self {
        Self {
            authority: Authority::first(&snapshot),
            snapshot,
            age_origin: at,
            refusal: None,
        }
    }

    fn refused(&self, refusal: Refusal) -> Self {
        Self {
            refusal: Some(refusal),
            ..self.clone()
        }
    }
}

impl<C> Published<C> {
    /// The snapshot served.
    pub fn snapshot(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }

    /// What the snapshot stands on.
    pub fn standing(&self) -> Standing {
        self.authority.standing()
    }

    /// The evidence age is counted from.
    pub fn age_origin(&self) -> &C {
        &self.age_origin
    }

    /// Why the latest read was refused, until a read applies or confirms.
    pub fn last_refusal(&self) -> Option<Refusal> {
        self.refusal
    }

    /// Whether the record is fresh, judged by `recent` over this record's own
    /// age origin.
    pub fn freshness(&self, recent: impl FnOnce(&C) -> bool) -> Freshness {
        if recent(&self.age_origin) {
            Freshness::Fresh
        } else {
            Freshness::Stale
        }
    }
}

impl<C: fmt::Debug> fmt::Debug for Publisher<C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Publisher")
            .field("record", &self.record)
            .finish_non_exhaustive()
    }
}

impl<C> fmt::Debug for Judged<'_, C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let verdict = match &self.verdict {
            Verdict::Refuse(refusal) => format!("Refuse({refusal:?})"),
            Verdict::Apply(snapshot, _) => format!("Apply(version {})", snapshot.version().get()),
            Verdict::Confirm(prior) => {
                format!("Confirm(version {})", prior.snapshot.version().get())
            }
        };
        formatter
            .debug_struct("Judged")
            .field("verdict", &verdict)
            .finish_non_exhaustive()
    }
}
