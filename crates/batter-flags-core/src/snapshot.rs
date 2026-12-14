mod relations;

pub(crate) use relations::{
    EntrySwitch, SwitchOverride, entry_switch, governed_breaks, switch_override,
};

use std::{collections::HashSet, fmt, sync::Arc};

use thiserror::Error;

use crate::{
    base::BaseInner,
    candidate::{Candidate, CandidateRow, WrittenFor},
    decision::{Freshness, SwitchState},
    declaration::{Entry, Kind},
    digest::{DigestRow, SnapshotDigest},
    encoding::{DecodedState, decode_state},
    key::FlagKey,
    version::Version,
};

/// The resolved [`Base`](crate::low_level::Base) supplies the catalog, process kind and missing
/// setting requirements for candidate validation.
#[derive(Clone)]
pub struct ValidationScope {
    pub(crate) base: Arc<BaseInner>,
}

impl ValidationScope {
    pub(crate) fn new(base: Arc<BaseInner>) -> Self {
        Self { base }
    }
}

impl fmt::Debug for ValidationScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValidationScope")
            .field("process_kind", &self.base.kind)
            .finish_non_exhaustive()
    }
}

/// Checks run in order of environment restriction, declaration match, encoding, variant,
/// required settings, then cross-flag invariants. Held flags use the declared base. A held
/// switch keeps its last published state or, if none exists, uses its safe state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HoldCause {
    /// The row's kind, value type or recorded fingerprint differs from the declaration.
    EntryTypeMismatch,
    /// The row's state is not exactly encoding 1: a higher encoding, an extra
    /// field or a field of the wrong shape.
    UnknownRowEncoding,
    /// The row selects a variant the declaration does not declare.
    UndeclaredVariant,
    /// The row selects a variant whose required settings were absent or empty
    /// in this process when it resolved.
    RequiresSettingsAbsent,
    /// The declaration is restricted with `only_in`, so the control plane never
    /// supplies it, in any environment class.
    EnvironmentRestricted,
    /// The row's variant, against what another flag this process kind owns
    /// serves, leaves a `requires`, `conflicts` or `both_or_none` invariant
    /// between the two unmet, a pair declared mode refuses to start with.
    InvariantUnmet,
}

impl HoldCause {
    /// Stable name for a cause returned by [`Snapshot::held`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EntryTypeMismatch => "entry_type_mismatch",
            Self::UnknownRowEncoding => "unknown_row_encoding",
            Self::UndeclaredVariant => "undeclared_variant",
            Self::RequiresSettingsAbsent => "requires_settings_absent",
            Self::EnvironmentRestricted => "environment_restricted",
            Self::InvariantUnmet => "invariant_unmet",
        }
    }
}

/// Structural corruption that invalidates the entire candidate. Errors omit candidate text.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum SnapshotRejection {
    /// A row repeats the key of an earlier row.
    #[error("row {row} repeats the key of an earlier row")]
    DuplicateKey {
        /// The position of the repeating row.
        row: usize,
    },
    /// The candidate was read for another scope than the
    /// [`Publisher`](crate::low_level::Publisher) it was offered to.
    #[error("the candidate was read for another scope")]
    ForeignScope,
}

/// A snapshot or a view was offered to a base it does not belong to.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("the snapshot was validated for another base")]
pub struct ForeignSnapshot;

/// Origin of a snapshot or carried switch state. Only the control plane can confirm a version.
/// A startup file supplies provisional state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Provenance {
    /// A control-plane read.
    ControlPlane,
    /// The last-good file.
    LastGoodFile,
}

impl Provenance {
    /// The provenance's name in diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ControlPlane => "control_plane",
            Self::LastGoodFile => "last_good_file",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Carried {
    pub(crate) state: SwitchState,
    pub(crate) since: Version,
    pub(crate) provenance: Provenance,
}

/// A held switch’s last published state, version and original source. Only states originating
/// in the control plane qualify for persistence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CarriedSwitch<'a> {
    key: &'a FlagKey,
    state: SwitchState,
    since: Version,
    provenance: Provenance,
}

impl<'a> CarriedSwitch<'a> {
    /// The kill switch.
    pub fn key(&self) -> &'a FlagKey {
        self.key
    }

    /// The state it keeps serving.
    pub fn state(&self) -> SwitchState {
        self.state
    }

    /// The version of the snapshot that last served the state as published.
    pub fn since(&self) -> Version {
        self.since
    }

    /// Where the state was first read from, however many holds ago.
    pub fn provenance(&self) -> Provenance {
        self.provenance
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntryState {
    Absent,
    Flag(usize),
    Switch(SwitchState),
    Held {
        cause: HoldCause,
        carried: Option<Carried>,
    },
}

/// Immutable result of validating one candidate against its scope. The digest includes held
/// rows as read, so changes at the same version remain detectable.
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, CivilDate, Expiry, Flag, SettingsPrefix, Toggle, Version,
///     low_level::{BaseBuilder, Candidate, CandidateRow, Snapshot},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
/// let new_checkout = catalog.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
/// let base = BaseBuilder::new(catalog.build(), serving)?.finish();
///
/// let scope = base.validation_scope();
/// let candidate = Candidate::new(&scope, Version::new(7))
///     .row(CandidateRow::flag(&new_checkout, Toggle::On, Version::new(7)))
///     .row(CandidateRow::new("retired_flag", "mode", "toggle", Version::new(3), r#"{"encoding":1,"variant":"on"}"#));
/// let snapshot = Snapshot::validate(candidate)?;
///
/// assert_eq!(snapshot.version(), Version::new(7));
/// assert_eq!(snapshot.unknown(), 1);
/// assert_eq!(snapshot.held(batter_flags_core::Freshness::Fresh).count(), 0);
/// # Ok(())
/// # }
/// ```
pub struct Snapshot {
    pub(crate) base: Arc<BaseInner>,
    pub(crate) version: Version,
    provenance: Provenance,
    digest: SnapshotDigest,
    pub(crate) entries: Box<[EntryState]>,
    stale: Option<Box<[EntryState]>>,
    unknown: usize,
    not_owned: usize,
}

impl Snapshot {
    /// Validates each owned row for publication or hold. Unknown and unowned rows are counted
    /// separately and ignored. Validation emits no evaluation event.
    ///
    /// # Errors
    /// Returns [`SnapshotRejection`] for structural corruption.
    pub fn validate(candidate: Candidate) -> Result<Self, SnapshotRejection> {
        let Candidate {
            base,
            version,
            provenance,
            rows,
            carried,
        } = candidate;
        let mut keys = HashSet::with_capacity(rows.len());
        if let Some(row) = rows.iter().position(|row| !keys.insert(&*row.key)) {
            return Err(SnapshotRejection::DuplicateKey { row });
        }
        let digest = SnapshotDigest::compute(
            version,
            rows.iter()
                .map(|row| DigestRow {
                    key: &row.key,
                    kind: &row.kind,
                    value_type: &row.value_type,
                    updated: row.updated,
                    state: &row.state,
                })
                .collect(),
        );
        let catalog = &base.catalog;
        let mut entries = vec![EntryState::Absent; catalog.entries.len()];
        let (mut unknown, mut not_owned) = (0, 0);
        for row in &rows {
            let index = FlagKey::new(&row.key)
                .ok()
                .and_then(|key| catalog.by_key.get(&key).copied());
            let Some(index) = index else {
                unknown += 1;
                continue;
            };
            let entry = &catalog.entries[index];
            if !entry.owners.contains(&base.kind) {
                not_owned += 1;
                continue;
            }
            entries[index] = classify(&base, index, entry, row, carried[index]);
        }
        let mut stale = entries.clone();
        relations::hold_unmet(&base, &mut entries, Freshness::Fresh);
        relations::hold_unmet(&base, &mut stale, Freshness::Stale);
        let stale = (stale != entries).then(|| stale.into_boxed_slice());
        Ok(Self {
            base,
            version,
            provenance,
            digest,
            entries: entries.into_boxed_slice(),
            stale,
            unknown,
            not_owned,
        })
    }

    pub(crate) fn entries_for(&self, freshness: Freshness) -> &[EntryState] {
        match (freshness, &self.stale) {
            (Freshness::Stale, Some(stale)) => stale,
            (Freshness::Stale, None) | (Freshness::Fresh, _) => &self.entries,
        }
    }

    /// The version the candidate was read at.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Where the candidate was read from.
    pub fn provenance(&self) -> Provenance {
        self.provenance
    }

    /// The digest of the candidate exactly as read, held rows included.
    pub fn digest(&self) -> SnapshotDigest {
        self.digest
    }

    /// How many rows named no declaration.
    pub fn unknown(&self) -> usize {
        self.unknown
    }

    /// How many rows named a declaration this process kind does not own.
    pub fn not_owned(&self) -> usize {
        self.not_owned
    }

    /// The kill switches whose held rows keep serving a state they last
    /// published, in declaration order.
    pub fn carried(&self) -> impl Iterator<Item = CarriedSwitch<'_>> + '_ {
        self.entries
            .iter()
            .zip(self.base.catalog.entries.iter())
            .filter_map(|(state, entry)| match state {
                EntryState::Held {
                    carried: Some(kept),
                    ..
                } => Some(CarriedSwitch {
                    key: &entry.key,
                    state: kept.state,
                    since: kept.since,
                    provenance: kept.provenance,
                }),
                _ => None,
            })
    }

    /// The entries a view of `freshness` holds, in declaration order, with
    /// why each is held. A stale view can hold more: a stale rule can engage
    /// a governing switch and so leave an invariant unmet.
    pub fn held(&self, freshness: Freshness) -> impl Iterator<Item = (&FlagKey, HoldCause)> + '_ {
        self.entries_for(freshness)
            .iter()
            .zip(self.base.catalog.entries.iter())
            .filter_map(|(state, entry)| match state {
                EntryState::Held { cause, .. } => Some((&entry.key, *cause)),
                _ => None,
            })
    }
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Snapshot")
            .field("version", &self.version)
            .field("provenance", &self.provenance)
            .field("digest", &self.digest)
            .field("unknown", &self.unknown)
            .field("not_owned", &self.not_owned)
            .finish_non_exhaustive()
    }
}

fn classify(
    base: &BaseInner,
    index: usize,
    entry: &Entry,
    row: &CandidateRow,
    carried: Option<Carried>,
) -> EntryState {
    let held = |cause| EntryState::Held {
        cause,
        carried: carried.filter(|_| entry.kind == Kind::Switch),
    };
    if entry.only_in.is_some() {
        return held(HoldCause::EnvironmentRestricted);
    }
    if *row.kind != *entry.kind.as_str() || *row.value_type != *entry.value_type.as_str() {
        return held(HoldCause::EntryTypeMismatch);
    }
    match row.written_for {
        WrittenFor::Declaration(fingerprint) if fingerprint != entry.fingerprint => {
            return held(HoldCause::EntryTypeMismatch);
        }
        WrittenFor::Declaration(_) | WrittenFor::Unrecorded => {}
    }
    match decode_state(entry.kind, &row.state) {
        None => held(HoldCause::UnknownRowEncoding),
        Some(DecodedState::Switch(state)) => EntryState::Switch(state),
        Some(DecodedState::Flag(variant)) => {
            let Some(chosen) = entry
                .variants
                .iter()
                .position(|declared| **declared == *variant)
            else {
                return held(HoldCause::UndeclaredVariant);
            };
            if base.settings_absent[index].contains(&entry.variants[chosen]) {
                held(HoldCause::RequiresSettingsAbsent)
            } else {
                EntryState::Flag(chosen)
            }
        }
    }
}
