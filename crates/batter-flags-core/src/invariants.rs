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
    #[cfg_attr(
        not(feature = "serde"),
        allow(
            dead_code,
            reason = "only the manifest replay, behind `serde`, reports them; a snapshot over a checked base leaves none"
        )
    )]
    pub(crate) unresolved: Vec<usize>,
}

// Canonical traversal makes the choice of held flag independent of declaration order. A hold
// can break another relation, but each repeat fixes at least one more flag at its base.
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
    let mut standings = standings.to_vec();
    let mut holds = Vec::new();
    loop {
        let before = holds.len();
        for &index in &order {
            let relation = &relations[index];
            if let Some((flag, held)) = unmet(relation, &standings) {
                standings[flag] = held;
                holds.push(Hold {
                    flag,
                    relation: index,
                });
            }
        }
        if holds.len() == before {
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
            return Judgement { holds, unresolved };
        }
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
