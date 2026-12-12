use std::{fmt, sync::Arc};

use crate::{
    base::BaseInner,
    decision::SwitchState,
    digest::DeclarationFingerprint,
    handle::{Flag, KillSwitch},
    key::name_or_placeholder,
    snapshot::{Carried, EntryState, ForeignSnapshot, Provenance, Snapshot, ValidationScope},
    version::Version,
};

/// Unchecked stored row, including its original state text. [`Snapshot::validate`] checks the
/// row against the running catalog. Loaders omit archived keys.
///
/// ```
/// use batter_flags_core::{Version, low_level::CandidateRow};
///
/// let row = CandidateRow::new("new_checkout", "release", "toggle", Version::new(7), r#"{"encoding":1,"variant":"on"}"#);
/// assert_eq!(row.state_text(), r#"{"encoding":1,"variant":"on"}"#);
/// ```
#[derive(Clone)]
pub struct CandidateRow {
    pub(crate) key: Box<str>,
    pub(crate) kind: Box<str>,
    pub(crate) value_type: Box<str>,
    pub(crate) updated: Version,
    pub(crate) state: Box<str>,
    pub(crate) written_for: WrittenFor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WrittenFor {
    Unrecorded,
    Declaration(DeclarationFingerprint),
}

impl CandidateRow {
    /// A row as read from a store or a file.
    pub fn new(
        key: &str,
        kind: &str,
        value_type: &str,
        updated_version: Version,
        state: &str,
    ) -> Self {
        Self {
            key: Box::from(key),
            kind: Box::from(kind),
            value_type: Box::from(value_type),
            updated: updated_version,
            state: Box::from(state),
            written_for: WrittenFor::Unrecorded,
        }
    }

    /// Attaches the original declaration fingerprint from a last-good file. A mismatch holds
    /// the row with `entry_type_mismatch` even if its kind and value type still match.
    ///
    /// ```
    /// use batter_flags_core::{
    ///     CatalogBuilder, CivilDate, Expiry, Flag, SettingsPrefix, Toggle, Version,
    ///     low_level::{BaseBuilder, Candidate, CandidateRow, HoldCause, Snapshot},
    /// };
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
    /// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
    /// let fast = catalog.release_flag("fast_path", Toggle::Off, expiry).declare()?;
    /// let other = catalog.release_flag("other_path", Toggle::Off, expiry).declare()?;
    /// let base = BaseBuilder::new(catalog.build(), serving)?.finish();
    /// let scope = base.validation_scope();
    ///
    /// let at = Version::new(3);
    /// let other_declaration = base.catalog().declarations().find(|d| d.key() == other.key()).unwrap();
    /// let stale = CandidateRow::flag(&fast, Toggle::On, at).written_for(other_declaration.fingerprint());
    /// let snapshot = Snapshot::validate(Candidate::from_last_good_file(&scope, at).row(stale))?;
    /// assert!(snapshot.held(batter_flags_core::Freshness::Fresh).any(|(key, cause)| key.as_str() == "fast_path"
    ///     && cause == HoldCause::EntryTypeMismatch));
    /// # Ok(())
    /// # }
    /// ```
    pub fn written_for(mut self, fingerprint: DeclarationFingerprint) -> Self {
        self.written_for = WrittenFor::Declaration(fingerprint);
        self
    }

    /// The canonical row for a release or mode flag at `variant`, with the
    /// state text a writer produces at encoding 1.
    pub fn flag<F: Flag>(flag: &F, variant: F::Value, updated_version: Version) -> Self {
        let handle = flag.handle();
        Self::new(
            flag.key().as_str(),
            handle.kind().as_str(),
            handle.value_type().as_str(),
            updated_version,
            &format!(
                "{{\"encoding\":1,\"variant\":\"{}\"}}",
                crate::value::FlagValue::variant(variant)
            ),
        )
    }

    /// The canonical row for a kill switch in `state`, with the state text a
    /// writer produces at encoding 1.
    pub fn switch(switch: &KillSwitch, state: SwitchState, updated_version: Version) -> Self {
        let handle = switch.handle();
        Self::new(
            switch.key().as_str(),
            handle.kind().as_str(),
            handle.value_type().as_str(),
            updated_version,
            &format!("{{\"encoding\":1,\"switch\":\"{}\"}}", state.as_str()),
        )
    }

    /// The row's key as read.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The row's kind tag as read.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The row's value-type tag as read.
    pub fn value_type(&self) -> &str {
        &self.value_type
    }

    /// The version that last changed the row.
    pub fn updated_version(&self) -> Version {
        self.updated
    }

    /// The state text, as it will be decoded and digested.
    pub fn state_text(&self) -> &str {
        &self.state
    }
}

impl fmt::Debug for CandidateRow {
    /// Shows the key only when it is a valid name, and never the state.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CandidateRow")
            .field("key", &name_or_placeholder(&self.key))
            .field("updated", &self.updated)
            .finish_non_exhaustive()
    }
}

/// Rows from one store or file read at a single version. A
/// [`Publisher`](crate::low_level::Publisher) rejects candidates read for another validation
/// scope.
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, SettingsPrefix, Version,
///     low_level::{BaseBuilder, Candidate, Snapshot},
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let base = BaseBuilder::new(catalog.build(), serving)?.finish();
/// let scope = base.validation_scope();
///
/// let snapshot = Snapshot::validate(Candidate::new(&scope, Version::new(1)))?;
/// assert_eq!(snapshot.version(), Version::new(1));
/// # Ok(())
/// # }
/// ```
pub struct Candidate {
    pub(crate) base: Arc<BaseInner>,
    pub(crate) version: Version,
    pub(crate) provenance: Provenance,
    pub(crate) rows: Vec<CandidateRow>,
    pub(crate) carried: Vec<Option<Carried>>,
}

impl Candidate {
    /// An empty candidate read from the control plane for `scope` at
    /// `version`.
    pub fn new(scope: &ValidationScope, version: Version) -> Self {
        Self::read_from(scope, version, Provenance::ControlPlane)
    }

    /// Starts a standalone file candidate. A publisher accepts files only through
    /// [`restore`](crate::low_level::Publisher::restore), before its first publication. A file
    /// cannot confirm a store snapshot.
    pub fn from_last_good_file(scope: &ValidationScope, version: Version) -> Self {
        Self::read_from(scope, version, Provenance::LastGoodFile)
    }

    fn read_from(scope: &ValidationScope, version: Version, provenance: Provenance) -> Self {
        Self {
            base: Arc::clone(&scope.base),
            version,
            provenance,
            rows: Vec::new(),
            carried: vec![None; scope.base.catalog.entries.len()],
        }
    }

    /// Adds a row.
    #[must_use]
    pub fn row(mut self, row: CandidateRow) -> Self {
        self.rows.push(row);
        self
    }

    /// Adds every row of `rows`.
    #[must_use]
    pub fn rows(mut self, rows: impl IntoIterator<Item = CandidateRow>) -> Self {
        self.rows.extend(rows);
        self
    }

    /// Carries the previous switch states into a standalone snapshot so holding a row cannot
    /// release an engaged switch. A publisher replaces this input with its own served states.
    ///
    /// # Errors
    /// Returns [`ForeignSnapshot`] if the previous snapshot belongs to another base.
    pub fn carrying(mut self, previous: &Snapshot) -> Result<Self, ForeignSnapshot> {
        if !Arc::ptr_eq(&self.base, &previous.base) {
            return Err(ForeignSnapshot);
        }
        self.carry_from(previous);
        Ok(self)
    }

    pub(crate) fn carry_from(&mut self, previous: &Snapshot) {
        debug_assert!(
            Arc::ptr_eq(&self.base, &previous.base),
            "a publisher carries only from a snapshot of its own scope"
        );
        for (slot, state) in self.carried.iter_mut().zip(previous.entries.iter()) {
            *slot = match state {
                EntryState::Switch(state) => Some(Carried {
                    state: *state,
                    since: previous.version,
                    provenance: previous.provenance(),
                }),
                EntryState::Held { carried, .. } => *carried,
                EntryState::Absent | EntryState::Flag(_) => None,
            };
        }
    }

    pub(crate) fn carry_nothing(&mut self) {
        self.carried.fill(None);
    }
}

impl fmt::Debug for Candidate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Candidate")
            .field("version", &self.version)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}
