use super::{Carried, EntryState, HoldCause};
use crate::{
    base::{BaseInner, BaseState},
    decision::{Freshness, SwitchState},
    declaration::{Entry, Invariant, StaleRule},
    invariants::{FlagStanding, Relation, judge},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SwitchOverride {
    Floor,
    StaleRule,
}

pub(crate) fn switch_override(
    base: &BaseInner,
    index: usize,
    freshness: Freshness,
) -> Option<SwitchOverride> {
    if base.states[index] == BaseState::Switch(Some(SwitchState::Engaged)) {
        return Some(SwitchOverride::Floor);
    }
    let rule = base.catalog.entries[index].stale_rule;
    (freshness == Freshness::Stale && rule == Some(StaleRule::EngageWhenStale))
        .then_some(SwitchOverride::StaleRule)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntrySwitch {
    Published(SwitchState),
    Carried(Carried),
    Safe(SwitchState),
}

pub(crate) fn entry_switch(declared: &Entry, entry: &EntryState) -> EntrySwitch {
    match entry {
        EntryState::Switch(state) => EntrySwitch::Published(*state),
        EntryState::Held {
            carried: Some(kept),
            ..
        } => EntrySwitch::Carried(*kept),
        EntryState::Absent | EntryState::Flag(_) | EntryState::Held { .. } => {
            EntrySwitch::Safe(SwitchState::safe_for(declared))
        }
    }
}

fn engaged(base: &BaseInner, entries: &[EntryState], index: usize, freshness: Freshness) -> bool {
    switch_override(base, index, freshness).is_some()
        || match entry_switch(&base.catalog.entries[index], &entries[index]) {
            EntrySwitch::Published(state) | EntrySwitch::Safe(state) => state.is_engaged(),
            EntrySwitch::Carried(kept) => kept.state.is_engaged(),
        }
}

pub(super) fn hold_unmet(base: &BaseInner, entries: &mut [EntryState], freshness: Freshness) {
    let catalog = &base.catalog;
    let mut nodes = Vec::new();
    let mut node_of = vec![None; catalog.entries.len()];
    for (index, entry) in catalog.entries.iter().enumerate() {
        if entry.owners.contains(&base.kind)
            && let Some(standing) = standing(base, entries, index, freshness)
        {
            node_of[index] = Some(nodes.len());
            nodes.push((index, standing));
        }
    }
    let mut relations = Vec::new();
    for &(index, _) in &nodes {
        let entry = &catalog.entries[index];
        for invariant in &entry.invariants {
            let other = catalog
                .by_key
                .get(&invariant.other)
                .and_then(|&other| node_of[other]);
            if let (Some(flag), Some(other)) = (node_of[index], other) {
                relations.push(Relation {
                    rule: invariant.rule,
                    flag,
                    variant: invariant.variant,
                    other,
                    other_variant: invariant.other_variant,
                });
            }
        }
    }
    if relations.is_empty() {
        return;
    }
    let keys: Vec<_> = nodes
        .iter()
        .map(|&(index, _)| &catalog.entries[index].key)
        .collect();
    let standings: Vec<_> = nodes.iter().map(|&(_, standing)| standing).collect();
    // Only an unchecked low-level base can leave both sides fixed in violation. Protected
    // startup rejects that base even under a governor override.
    for hold in judge(&keys, &standings, &relations).holds {
        entries[nodes[hold.flag].0] = EntryState::Held {
            cause: HoldCause::InvariantUnmet,
            carried: None,
        };
    }
}

fn standing<'a>(
    base: &'a BaseInner,
    entries: &[EntryState],
    index: usize,
    freshness: Freshness,
) -> Option<FlagStanding<'a>> {
    let entry = &base.catalog.entries[index];
    let default = entry.default_variant?;
    let based = based(base, index);
    if let Some(governing) = &entry.governed_by
        && engaged(base, entries, governing.index, freshness)
    {
        return Some(FlagStanding::Fixed(default));
    }
    Some(match entries[index] {
        EntryState::Flag(chosen) => FlagStanding::Published {
            variant: entry.variants[chosen],
            base: based,
        },
        EntryState::Absent | EntryState::Switch(_) | EntryState::Held { .. } => {
            FlagStanding::Fixed(based)
        }
    })
}

pub(crate) fn governed_breaks(base: &BaseInner) -> Vec<&Invariant> {
    let catalog = &base.catalog;
    let judged = |index: usize| {
        let entry = &catalog.entries[index];
        entry.default_variant.is_some() && entry.owners.contains(&base.kind)
    };
    let floor =
        |switch: usize| base.states[switch] == BaseState::Switch(Some(SwitchState::Engaged));
    let mut breaks = Vec::new();
    for (index, entry) in catalog.entries.iter().enumerate() {
        if !judged(index) {
            continue;
        }
        for invariant in &entry.invariants {
            let Some(&other) = catalog.by_key.get(&invariant.other) else {
                continue;
            };
            if !judged(other) {
                continue;
            }
            let mut open: Vec<usize> = [index, other]
                .iter()
                .filter_map(|&flag| catalog.entries[flag].governed_by.as_ref())
                .map(|governing| governing.index)
                .filter(|&switch| !floor(switch))
                .collect();
            open.dedup();
            let breaks_under = |engaged: &[usize]| {
                let served = |flag: usize| {
                    let entry = &catalog.entries[flag];
                    match &entry.governed_by {
                        Some(governing)
                            if floor(governing.index) || engaged.contains(&governing.index) =>
                        {
                            entry.default_variant.unwrap_or_default()
                        }
                        Some(_) | None => based(base, flag),
                    }
                };
                !invariant.holds(served(index), served(other))
            };
            // Each flag has at most one governor, so checking every subset takes at most four
            // combinations.
            let assignments: Vec<&[usize]> = match open.len() {
                0 => vec![&[]],
                1 => vec![&[], &open[..1]],
                _ => vec![&[], &open[..1], &open[1..2], &open[..2]],
            };
            if assignments.iter().any(|engaged| breaks_under(engaged)) {
                breaks.push(invariant);
            }
        }
    }
    breaks
}

fn based(base: &BaseInner, index: usize) -> &'static str {
    let entry = &base.catalog.entries[index];
    match base.states[index] {
        BaseState::Flag(Some(chosen)) => entry.variants[chosen],
        BaseState::Flag(None) | BaseState::Switch(_) => entry.default_variant.unwrap_or_default(),
    }
}
