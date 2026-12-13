use super::{Manifest, ManifestEntry, ManifestInvariant, ManifestOwners};
use crate::{
    invariants::{FlagStanding, Relation, judge},
    key::FlagKey,
};

/// A flag a process would hold for an unmet invariant, with the invariant
/// that held it.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct InvariantHold {
    /// The flag held: it serves its declared base.
    pub held: FlagKey,
    /// The flag the invariant is declared on.
    pub flag: FlagKey,
    /// The invariant.
    pub invariant: ManifestInvariant,
}

/// What a process of one kind would make of the invariants it judges.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InvariantJudgement {
    /// The flags it would hold, in the order it holds them.
    pub holds: Vec<InvariantHold>,
    /// The invariants it would leave unmet because neither flag can be held:
    /// both stand fixed. Never any when every fixed standing is a code
    /// default, which the catalog builder checks pairwise.
    pub unresolved: Vec<(FlagKey, ManifestInvariant)>,
}

impl Manifest {
    /// Computes the same invariant holds as snapshot validation for this kind’s owned flags.
    /// Supply each flag’s standing before invariant checks and `None` for switches. Unknown
    /// kinds own only universally owned flags.
    ///
    /// ```
    /// use batter_flags_core::{CatalogBuilder, SettingsPrefix, FlagStanding, Toggle};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let (mut builder, _, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
    /// let ledger_v2 = builder.mode_flag("ledger_v2", Toggle::Off).declare()?;
    /// let ledger_audit = builder.mode_flag("ledger_audit", Toggle::Off).declare()?;
    /// builder.requires(&ledger_v2, Toggle::On, &ledger_audit, Toggle::On)?;
    /// let manifest = builder.build().manifest();
    ///
    /// let holds = manifest.invariant_holds("serving", |entry| {
    ///     Some(match entry.key().as_str() {
    ///         "ledger_v2" => FlagStanding::Published { variant: "on", base: "off" },
    ///         _ => FlagStanding::Fixed("off"),
    ///     })
    /// });
    /// assert_eq!(holds.holds.len(), 1);
    /// assert_eq!(holds.holds[0].held.as_str(), "ledger_v2");
    /// assert!(holds.unresolved.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn invariant_holds<'a>(
        &'a self,
        kind: &str,
        mut standing: impl FnMut(&'a ManifestEntry) -> Option<FlagStanding<'a>>,
    ) -> InvariantJudgement {
        let owned = |entry: &ManifestEntry| match entry.owners() {
            ManifestOwners::All => true,
            ManifestOwners::Only(kinds) => kinds
                .binary_search_by(|owner| owner.as_str().cmp(kind))
                .is_ok(),
        };
        let mut nodes: Vec<(&ManifestEntry, FlagStanding<'a>)> = Vec::new();
        for entry in self.flags() {
            if owned(entry)
                && let Some(stands) = standing(entry)
            {
                nodes.push((entry, stands));
            }
        }
        let node_of = |key: &FlagKey| {
            nodes
                .binary_search_by(|(entry, _)| entry.key().cmp(key))
                .ok()
        };
        let mut relations = Vec::new();
        let mut stated: Vec<(&ManifestEntry, &ManifestInvariant)> = Vec::new();
        for (flag, (entry, _)) in nodes.iter().enumerate() {
            for invariant in entry.invariants() {
                if let Some(other) = node_of(invariant.other()) {
                    relations.push(Relation {
                        rule: invariant.rule(),
                        flag,
                        variant: invariant.variant(),
                        other,
                        other_variant: invariant.other_variant(),
                    });
                    stated.push((entry, invariant));
                }
            }
        }
        let keys: Vec<_> = nodes.iter().map(|(entry, _)| entry.key()).collect();
        let standings: Vec<_> = nodes.iter().map(|(_, stands)| *stands).collect();
        let judgement = judge(&keys, &standings, &relations);
        InvariantJudgement {
            holds: judgement
                .holds
                .into_iter()
                .map(|hold| {
                    let (declared_on, invariant) = stated[hold.relation];
                    InvariantHold {
                        held: keys[hold.flag].clone(),
                        flag: declared_on.key().clone(),
                        invariant: invariant.clone(),
                    }
                })
                .collect(),
            unresolved: judgement
                .unresolved
                .into_iter()
                .map(|relation| {
                    let (declared_on, invariant) = stated[relation];
                    (declared_on.key().clone(), invariant.clone())
                })
                .collect(),
        }
    }
}
