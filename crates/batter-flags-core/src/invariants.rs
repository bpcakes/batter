use std::collections::BTreeSet;

use crate::{declaration::InvariantRule, key::FlagKey};

/// What a release or mode flag serves before invariants are judged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlagStanding<'a> {
    /// A published variant; holding the flag serves `base` in its place.
    Published {
        /// The published variant.
        variant: &'a str,
        /// The declared base a hold serves instead.
        base: &'a str,
    },
    /// A variant no hold changes: the declared base, or the code default a
    /// governing kill switch overrides the flag to.
    Fixed(&'a str),
}

impl<'a> FlagStanding<'a> {
    fn served(self) -> &'a str {
        match self {
            Self::Published { variant, .. } | Self::Fixed(variant) => variant,
        }
    }

    fn held(self) -> Option<Self> {
        match self {
            Self::Published { base, .. } => Some(Self::Fixed(base)),
            Self::Fixed(_) => None,
        }
    }
}

pub(crate) struct Relation<'a> {
    pub(crate) rule: InvariantRule,
    pub(crate) flag: usize,
    pub(crate) variant: &'a str,
    pub(crate) other: usize,
    pub(crate) other_variant: &'a str,
}

impl Relation<'_> {
    fn holds(&self, variant: &str, other_variant: &str) -> bool {
        self.rule
            .admits((variant, self.variant), (other_variant, self.other_variant))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Hold {
    pub(crate) flag: usize,
    pub(crate) relation: usize,
}

pub(crate) struct Judgement {
    pub(crate) holds: Vec<Hold>,
    #[cfg(test)]
    visits: usize,
    #[cfg_attr(
        not(feature = "serde"),
        allow(
            dead_code,
            reason = "only the manifest replay, behind `serde`, reports them; a snapshot over a checked base leaves none"
        )
    )]
    pub(crate) unresolved: Vec<usize>,
}

pub(crate) fn judge(
    keys: &[&FlagKey],
    standings: &[FlagStanding<'_>],
    relations: &[Relation<'_>],
) -> Judgement {
    let mut order: Vec<usize> = (0..relations.len()).collect();
    order.sort_by(|&a, &b| {
        let (a, b) = (&relations[a], &relations[b]);
        (
            keys[a.flag],
            a.rule,
            a.variant,
            keys[a.other],
            a.other_variant,
        )
            .cmp(&(
                keys[b.flag],
                b.rule,
                b.variant,
                keys[b.other],
                b.other_variant,
            ))
    });
    let mut touching = vec![Vec::new(); standings.len()];
    for (rank, &index) in order.iter().enumerate() {
        let relation = &relations[index];
        touching[relation.flag].push(rank);
        touching[relation.other].push(rank);
    }
    let mut standings = standings.to_vec();
    let mut holds = Vec::new();
    #[cfg(test)]
    let mut visits = 0;
    let mut pending: BTreeSet<_> = (0..order.len()).map(|rank| (0_usize, rank)).collect();
    while let Some((pass, rank)) = pending.pop_first() {
        #[cfg(test)]
        {
            visits += 1;
        }
        let index = order[rank];
        if let Some((flag, held)) = unmet(&relations[index], &standings) {
            standings[flag] = held;
            holds.push(Hold {
                flag,
                relation: index,
            });
            // Preserve a full canonical scan's order. Only relations touching this flag
            // can change, and ranks already visited wait for the next pass.
            for &affected in &touching[flag] {
                pending.insert((pass + usize::from(affected <= rank), affected));
            }
        }
    }
    let unresolved = order
        .into_iter()
        .filter(|&index| {
            let relation = &relations[index];
            !relation.holds(
                standings[relation.flag].served(),
                standings[relation.other].served(),
            )
        })
        .collect();
    Judgement {
        holds,
        unresolved,
        #[cfg(test)]
        visits,
    }
}

fn unmet<'a>(
    relation: &Relation<'_>,
    standings: &[FlagStanding<'a>],
) -> Option<(usize, FlagStanding<'a>)> {
    let (variant, other_variant) = (
        standings[relation.flag].served(),
        standings[relation.other].served(),
    );
    if relation.holds(variant, other_variant) {
        return None;
    }
    let candidates = [relation.flag, relation.other]
        .map(|index| standings[index].held().map(|held| (index, held)));
    let meets = |&(index, held): &(usize, FlagStanding<'a>)| {
        if index == relation.flag {
            relation.holds(held.served(), other_variant)
        } else {
            relation.holds(variant, held.served())
        }
    };
    candidates
        .into_iter()
        .flatten()
        .find(meets)
        .or_else(|| candidates.into_iter().flatten().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use FlagStanding::{Fixed, Published};
    use InvariantRule::{BothOrNone, Conflicts, Requires};

    fn relation(flag: usize, rule: InvariantRule, other: usize) -> Relation<'static> {
        Relation {
            rule,
            flag,
            variant: "on",
            other,
            other_variant: "on",
        }
    }

    fn full_scan(
        mut standings: [FlagStanding<'static>; 3],
        relations: &[Relation<'_>],
    ) -> (Vec<Hold>, Vec<usize>) {
        let mut holds = Vec::new();
        loop {
            let before = holds.len();
            for (index, relation) in relations.iter().enumerate().rev() {
                if let Some((flag, held)) = unmet(relation, &standings) {
                    standings[flag] = held;
                    holds.push(Hold {
                        flag,
                        relation: index,
                    });
                }
            }
            if holds.len() == before {
                break;
            }
        }
        let unresolved = relations
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, rule)| {
                !rule.holds(
                    standings[rule.flag].served(),
                    standings[rule.other].served(),
                )
            })
            .map(|(index, _)| index)
            .collect();
        (holds, unresolved)
    }

    #[test]
    fn affected_relations_match_canonical_full_scans_for_cycles_and_fixed_flags() {
        let keys = ["c", "a", "b"].map(|name| FlagKey::new(name).expect("key"));
        let keys = keys.each_ref();
        // Reverse canonical order makes the reference scan independent of the sort.
        let edges = [
            (0, Requires, 2),
            (0, Conflicts, 1),
            (2, Requires, 0),
            (2, Requires, 1),
            (1, Conflicts, 0),
            (1, BothOrNone, 2),
        ];
        let states = [
            Fixed("off"),
            Fixed("on"),
            Published {
                variant: "off",
                base: "off",
            },
            Published {
                variant: "off",
                base: "on",
            },
            Published {
                variant: "on",
                base: "off",
            },
            Published {
                variant: "on",
                base: "on",
            },
        ];
        for subset in 0..1_usize << edges.len() {
            let relations: Vec<_> = edges
                .iter()
                .enumerate()
                .filter(|(index, _)| subset & (1 << index) != 0)
                .map(|(_, &(flag, rule, other))| relation(flag, rule, other))
                .collect();
            for a in states {
                for b in states {
                    for c in states {
                        let input = [c, a, b];
                        let actual = judge(&keys, &input, &relations);
                        assert_eq!(
                            (actual.holds, actual.unresolved),
                            full_scan(input, &relations),
                            "subset {subset}, standings {input:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn reverse_cascade_checks_at_most_three_times_per_relation() {
        const SIZE: usize = 10_000;
        let keys: Vec<_> = (0..SIZE)
            .map(|i| FlagKey::new(&format!("f{i:05}")).expect("key"))
            .collect();
        let keys: Vec<_> = keys.iter().collect();
        let relations: Vec<_> = (0..SIZE - 1)
            .map(|i| relation(i, Requires, i + 1))
            .collect();
        let mut input = vec![
            Published {
                variant: "on",
                base: "off"
            };
            SIZE
        ];
        input[SIZE - 1] = Published {
            variant: "off",
            base: "off",
        };
        let actual = judge(&keys, &input, &relations);
        assert!(
            actual.visits <= 3 * relations.len(),
            "{} visits",
            actual.visits
        );
        assert!(
            actual.unresolved.is_empty(),
            "holding every predecessor suffices"
        );
        assert_eq!(actual.holds.len(), SIZE - 1, "all predecessors held");
        for (index, hold) in actual.holds.iter().rev().enumerate() {
            assert_eq!(
                *hold,
                Hold {
                    flag: index,
                    relation: index
                },
                "cascade order"
            );
        }
    }
}
