use std::collections::{BTreeMap, BTreeSet};

use batter_flags_core::{
    FlagKey, FlagStanding, InvariantHold, InvariantRule, Manifest, ManifestEntry, SafeState,
    SwitchState, low_level::DecodedState,
};
use batter_sqlx::PgScopedSql;
use sqlx::Row;

use crate::{StoreError, state::Shape};

/// What the flags of an unmet invariant were judged by.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Basis {
    /// Both flags by their stored rows or the write itself.
    StoredRows,
    /// The writer used a code default for at least one flag because of a missing
    /// or unusable row, an engaged governor or an earlier invariant hold.
    /// A process's settings or retained switch state can give it a different value.
    CodeDefault,
}

/// A possible invariant hold in a process kind that owns both flags.
/// A process that finds the invariant unmet serves the held flag's
/// declared base until the invariant is met.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UnmetInvariant {
    /// The flag that may be held.
    pub held: FlagKey,
    /// The relation.
    pub rule: InvariantRule,
    /// The flag the invariant is declared on.
    pub flag: FlagKey,
    /// The variant of `flag` the invariant speaks about.
    pub variant: String,
    /// The other flag.
    pub other: FlagKey,
    /// The variant of `other` the invariant speaks about.
    pub other_variant: String,
    /// What the two flags were judged by.
    pub basis: Basis,
}

/// What may delay or override a write, judged in its transaction across the
/// possible states of switches that processes hold.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Deferral {
    /// Possible new holds, sorted. The written flag is also listed if it
    /// could remain held. A hold may depend on a retained switch state.
    pub unmet: Vec<UnmetInvariant>,
    /// Sorted switches that may override the flag in at least one declaring catalog.
    /// A process that cannot read a switch's row may retain a released state
    /// even when another process retains an engaged one.
    pub overridden_by: Vec<FlagKey>,
    /// Catalogs of Live or Silent declarers nothing of which was judged, by
    /// cause; `None` when every such catalog was judged.
    pub unjudged: Option<UnjudgedCatalogs>,
    /// Whether a retained catalog requires coordination. Processes poll independently
    /// even when the writer accepts a coordinated flip.
    pub flip: crate::Coordination,
}

/// Counts catalogs of Live or Silent declarers whose invariants the writer could not evaluate.
/// Neither count tells which switches a process has read or held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnjudgedCatalogs {
    undecodable: usize,
    held_governors: usize,
}

impl UnjudgedCatalogs {
    fn new(undecodable: usize, held_governors: usize) -> Option<Self> {
        (undecodable + held_governors > 0).then_some(Self {
            undecodable,
            held_governors,
        })
    }

    /// Catalogs whose manifest this writer cannot decode.
    pub fn undecodable(self) -> usize {
        self.undecodable
    }

    /// Decoded catalogs where more than four governing switches have stored rows
    /// this writer cannot decode against their declarations.
    pub fn held_governors(self) -> usize {
        self.held_governors
    }

    /// Every unjudged catalog, whatever its cause.
    pub fn total(self) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::new(self.undecodable + self.held_governors)
            .unwrap_or(std::num::NonZeroUsize::MIN)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Written<'a> {
    Flag(&'a str),
    Switch(SwitchState),
}

const MAX_HELD_GOVERNORS: usize = 4;
const REPLAY_BATCH: usize = 256;

#[derive(Default)]
struct Predictions {
    unmet: BTreeSet<UnmetInvariant>,
    overridden_by: BTreeSet<FlagKey>,
}

pub(crate) async fn judge(
    sql: &mut PgScopedSql<'_>,
    key: &FlagKey,
    written: Written<'_>,
    manifests: &[String],
) -> Result<Deferral, StoreError> {
    let mut predictions = Predictions::default();
    let (mut undecodable, mut held_governors) = (0, 0);
    let mut decoded = Vec::new();
    let mut names = BTreeSet::new();
    for manifest in manifests {
        tokio::task::yield_now().await;
        let Ok(manifest) = serde_json::from_str::<Manifest>(manifest) else {
            undecodable += 1;
            continue;
        };
        names.extend(manifest.flags().iter().map(|e| e.key().as_str().to_owned()));
        decoded.push(manifest);
    }
    let rows = Rows(stored(sql, names.into_iter().collect()).await?);
    for manifest in &decoded {
        tokio::task::yield_now().await;
        // Each process can retain a different last state for each held governor. Check every
        // possible combination.
        let held: BTreeSet<&FlagKey> = manifest
            .flags()
            .iter()
            .filter_map(ManifestEntry::governed_by)
            .filter(|switch| {
                manifest
                    .flag(switch.as_str())
                    .is_some_and(|entry| matches!(rows.read(entry), Read::Undecodable))
            })
            .collect();
        let held: Vec<&FlagKey> = held.into_iter().collect();
        if held.len() > MAX_HELD_GOVERNORS {
            held_governors += 1;
            continue;
        }
        for subset in 0..1_usize << held.len() {
            let engaged: BTreeSet<&FlagKey> = held
                .iter()
                .enumerate()
                .filter(|(bit, _)| subset & (1 << bit) != 0)
                .map(|(_, switch)| *switch)
                .collect();
            judge_catalog(manifest, &rows, key, written, &engaged, &mut predictions).await;
        }
    }
    Ok(Deferral {
        unjudged: UnjudgedCatalogs::new(undecodable, held_governors),
        unmet: predictions.unmet.into_iter().collect(),
        overridden_by: predictions.overridden_by.into_iter().collect(),
        ..Deferral::default()
    })
}

async fn judge_catalog(
    manifest: &Manifest,
    rows: &Rows,
    key: &FlagKey,
    written: Written<'_>,
    engaged: &BTreeSet<&FlagKey>,
    predictions: &mut Predictions,
) {
    for kind in manifest.process_kinds() {
        let before = Judged::new(manifest, rows, None, engaged);
        let held_before: BTreeSet<FlagKey> = manifest
            .invariant_holds(kind, |entry| before.standing(entry))
            .holds
            .into_iter()
            .map(|hold| hold.held)
            .collect();
        // The transaction owner can observe interruption or expiry only between polls.
        tokio::task::yield_now().await;
        let after = Judged::new(manifest, rows, Some((key, written)), engaged);
        let mut published = BTreeSet::new();
        let judgement = manifest.invariant_holds(kind, |entry| {
            let standing = after.standing(entry)?;
            if matches!(standing, FlagStanding::Published { .. }) {
                published.insert(entry.key());
            }
            Some(standing)
        });
        for (index, hold) in judgement.holds.into_iter().enumerate() {
            if index > 0 && index.is_multiple_of(REPLAY_BATCH) {
                tokio::task::yield_now().await;
            }
            let basis =
                if published.contains(&hold.flag) && published.contains(hold.invariant.other()) {
                    Basis::StoredRows
                } else {
                    Basis::CodeDefault
                };
            // Even a pre-existing hold substitutes the default for all later judgements.
            published.remove(&hold.held);
            if hold.held == *key || !held_before.contains(&hold.held) {
                predictions
                    .unmet
                    .insert(UnmetInvariant::from_hold(hold, basis));
            }
        }
        tokio::task::yield_now().await;
    }
    if let (Written::Flag(variant), Some(entry)) = (written, manifest.flag(key.as_str()))
        && let Some(switch) = entry.governed_by()
        && entry.default_variant() != Some(variant)
        && Judged::new(manifest, rows, None, engaged).engaged(switch)
    {
        predictions.overridden_by.insert(switch.clone());
    }
}

struct Rows(BTreeMap<String, StoredValue>);

enum StoredValue {
    Flag { shape: Shape, variant: String },
    Switch(SwitchState),
    Undecodable,
}

impl StoredValue {
    fn decode(kind: &str, value_type: &str, text: &str) -> Self {
        let Ok(shape) = Shape::from_tags(kind, value_type) else {
            return Self::Undecodable;
        };
        match shape.decode(text) {
            Some(DecodedState::Flag(variant)) => Self::Flag {
                shape,
                variant: variant.into_owned(),
            },
            Some(DecodedState::Switch(state)) => Self::Switch(state),
            None => Self::Undecodable,
        }
    }
}

impl Rows {
    fn read(&self, entry: &ManifestEntry) -> Read<'_> {
        let tags = (entry.kind().as_str(), entry.value_type().as_str());
        match self.0.get(entry.key().as_str()) {
            None => Read::Absent,
            Some(StoredValue::Flag { shape, variant })
                if shape.tags() == tags && entry.variants().binary_search(variant).is_ok() =>
            {
                Read::Flag(variant)
            }
            Some(StoredValue::Switch(state)) if Shape::Switch.tags() == tags => {
                Read::Switch(*state)
            }
            Some(StoredValue::Flag { .. } | StoredValue::Switch(_) | StoredValue::Undecodable) => {
                Read::Undecodable
            }
        }
    }
}

enum Read<'a> {
    Absent,
    Undecodable,
    Flag(&'a str),
    Switch(SwitchState),
}

struct Judged<'a> {
    manifest: &'a Manifest,
    rows: &'a Rows,
    written: Option<(&'a FlagKey, Written<'a>)>,
    held_engaged: &'a BTreeSet<&'a FlagKey>,
}

impl<'a> Judged<'a> {
    fn new(
        manifest: &'a Manifest,
        rows: &'a Rows,
        written: Option<(&'a FlagKey, Written<'a>)>,
        held_engaged: &'a BTreeSet<&'a FlagKey>,
    ) -> Self {
        Self {
            manifest,
            rows,
            written,
            held_engaged,
        }
    }

    fn standing(&self, entry: &'a ManifestEntry) -> Option<FlagStanding<'a>> {
        let default = entry.default_variant()?;
        if let Some(switch) = entry.governed_by()
            && self.engaged(switch)
        {
            return Some(FlagStanding::Fixed(default));
        }
        let served = match self.written {
            Some((key, Written::Flag(variant))) if key == entry.key() => Some(variant),
            Some((key, _)) if key == entry.key() => None,
            Some(_) | None => match self.rows.read(entry) {
                Read::Flag(variant) => Some(variant),
                Read::Switch(_) | Read::Absent | Read::Undecodable => None,
            },
        };
        let served = served.filter(|variant| {
            entry.only_in().is_none()
                && entry
                    .variants()
                    .binary_search_by(|declared| declared.as_str().cmp(variant))
                    .is_ok()
        });
        Some(match served {
            Some(variant) => FlagStanding::Published {
                variant,
                base: default,
            },
            None => FlagStanding::Fixed(default),
        })
    }

    fn engaged(&self, key: &FlagKey) -> bool {
        if let Some((written, Written::Switch(state))) = self.written
            && written == key
        {
            return state.is_engaged();
        }
        let Some(entry) = self.manifest.flag(key.as_str()) else {
            return false;
        };
        match self.rows.read(entry) {
            Read::Switch(state) => state.is_engaged(),
            Read::Undecodable => self.held_engaged.contains(key),
            Read::Flag(_) | Read::Absent => entry.safe_state() == Some(SafeState::Engaged),
        }
    }
}

impl UnmetInvariant {
    fn from_hold(hold: InvariantHold, basis: Basis) -> Self {
        Self {
            held: hold.held,
            rule: hold.invariant.rule(),
            flag: hold.flag,
            variant: hold.invariant.variant().to_owned(),
            other: hold.invariant.other().clone(),
            other_variant: hold.invariant.other_variant().to_owned(),
            basis,
        }
    }
}

async fn stored(
    sql: &mut PgScopedSql<'_>,
    names: Vec<String>,
) -> Result<BTreeMap<String, StoredValue>, StoreError> {
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT name, kind, value_type, state::text FROM flags.flag_state \
         WHERE name = ANY($1) AND archived_version IS NULL",
    )
    .bind(names)
    .fetch_all(sql.executor())
    .await?;
    let mut stored = BTreeMap::new();
    for (index, row) in rows.into_iter().enumerate() {
        if index.is_multiple_of(REPLAY_BATCH) {
            tokio::task::yield_now().await;
        }
        let value = StoredValue::decode(
            row.try_get("kind")?,
            row.try_get("value_type")?,
            row.try_get("state")?,
        );
        stored.insert(row.try_get("name")?, value);
    }
    Ok(stored)
}

pub(crate) fn written(state: &serde_json::Value) -> Option<Written<'_>> {
    if let Some(variant) = state.get("variant").and_then(serde_json::Value::as_str) {
        return Some(Written::Flag(variant));
    }
    match state.get("switch").and_then(serde_json::Value::as_str)? {
        "engaged" => Some(Written::Switch(SwitchState::Engaged)),
        "released" => Some(Written::Switch(SwitchState::Released)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WriteInterrupt;
    use batter_flags_core::{CatalogBuilder, SettingsPrefix, Toggle};

    #[tokio::test]
    async fn a_write_can_be_interrupted_between_process_kinds() {
        let (mut builder, serving, _) = CatalogBuilder::new(
            SettingsPrefix::new("FLAG_").expect("prefix"),
            "serving",
            "hosted",
        )
        .expect("catalog");
        let worker = builder.process_kind("worker").expect("second kind");
        let required = builder
            .mode_flag("required", Toggle::Off)
            .declare()
            .expect("required");
        let mut rows = Rows(BTreeMap::new());
        for (name, kind) in [("frontend", &serving), ("background", &worker)] {
            let flag = builder
                .mode_flag(name, Toggle::Off)
                .owned_only_by(kind)
                .declare()
                .expect("dependent");
            builder
                .requires(&flag, Toggle::On, &required, Toggle::On)
                .expect("relation");
        }
        for name in ["required", "frontend", "background"] {
            rows.0.insert(
                name.into(),
                StoredValue::Flag {
                    shape: Shape::ModeToggle,
                    variant: "on".into(),
                },
            );
        }
        let manifest = builder.build().manifest();
        let key = FlagKey::new("required").expect("key");
        let engaged = BTreeSet::new();
        let mut predictions = Predictions::default();
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut interrupt = WriteInterrupt::new(receive);
        {
            let replay = judge_catalog(
                &manifest,
                &rows,
                &key,
                Written::Flag("off"),
                &engaged,
                &mut predictions,
            );
            tokio::pin!(replay);
            for _ in 0..2 {
                tokio::select! {
                    biased;
                    () = &mut replay => panic!("replay did not yield after each judgement"),
                    () = std::future::ready(()) => {}
                }
            }
            send.send(()).expect("interrupt still armed");
            tokio::select! {
                biased;
                () = interrupt.wait() => {}
                () = &mut replay => panic!("second kind ran before interrupt"),
            }
        }
        let held: Vec<_> = predictions
            .unmet
            .iter()
            .map(|hold| hold.held.as_str())
            .collect();
        assert_eq!(held, ["frontend"], "only the first kind was judged");
        let mut complete = Predictions::default();
        judge_catalog(
            &manifest,
            &rows,
            &key,
            Written::Flag("off"),
            &engaged,
            &mut complete,
        )
        .await;
        assert_eq!(complete.unmet.len(), 2, "each kind has its own new hold");
    }
}
