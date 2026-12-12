use std::collections::BTreeMap;

use batter_core::settings::SettingsSource;
use batter_flags_core::{
    Catalog, FlagKey, Invariant, SafeState, SettingName, low_level::BaseBuilder,
};

use super::{
    applicability::{Applicability, Process},
    error::DeclaredError,
    read::{Literal, read},
};

struct Record {
    key: FlagKey,
    applicability: Applicability,
    literal: Option<Literal>,
    default_variant: Option<&'static str>,
    requires: Vec<(&'static str, Vec<SettingName>)>,
    invariants: Vec<Invariant>,
    governed_by: Option<FlagKey>,
    safe_state: Option<SafeState>,
    settings_absent: Vec<&'static str>,
}

impl Record {
    fn variant(&self) -> Option<&'static str> {
        match self.literal {
            Some(Literal::Variant(variant)) => Some(variant),
            Some(Literal::Switch(_)) | None => self.default_variant,
        }
    }
}

pub(super) struct Plan {
    records: Vec<Record>,
}

impl Plan {
    pub(super) fn read(
        catalog: &Catalog,
        process: Process<'_>,
        source: &SettingsSource,
    ) -> Result<Self, DeclaredError> {
        let mut plan = Self::declared(catalog, process, source)?;
        retired(catalog, source)?;
        unknown(catalog, source)?;
        plan.required_settings(source)?;
        plan.invariants()?;
        Ok(plan)
    }

    fn declared(
        catalog: &Catalog,
        process: Process<'_>,
        source: &SettingsSource,
    ) -> Result<Self, DeclaredError> {
        let mut records = Vec::with_capacity(catalog.declarations().len());
        for declared in catalog.declarations() {
            let found = read(source, &declared, process)?;
            records.push(Record {
                key: declared.key().clone(),
                applicability: found.applicability,
                literal: found.literal,
                default_variant: declared.default_variant(),
                requires: declared
                    .requires_settings()
                    .map(|(variant, names)| (variant, names.to_vec()))
                    .collect(),
                invariants: declared.invariants().to_vec(),
                governed_by: declared.governed_by().cloned(),
                safe_state: declared.safe_state(),
                settings_absent: Vec::new(),
            });
        }
        Ok(Self { records })
    }

    // Pin readers can lack settings the writer had, even for flags they never evaluate live.
    fn required_settings(&mut self, source: &SettingsSource) -> Result<(), DeclaredError> {
        for record in &mut self.records {
            if !record.applicability.replays_pins() {
                continue;
            }
            for (variant, names) in &record.requires {
                let missing: Vec<SettingName> = names
                    .iter()
                    .filter(|name| {
                        source
                            .get(name.as_str())
                            .is_none_or(|value| value.is_empty())
                    })
                    .cloned()
                    .collect();
                if missing.is_empty() {
                    continue;
                }
                if record.literal == Some(Literal::Variant(variant)) {
                    return Err(DeclaredError::RequiredSettings {
                        key: record.key.clone(),
                        variant,
                        names: missing,
                    });
                }
                record.settings_absent.push(variant);
            }
        }
        Ok(())
    }

    fn invariants(&self) -> Result<(), DeclaredError> {
        let engaged = |switch: &FlagKey| {
            self.records
                .iter()
                .find(|record| &record.key == switch)
                .is_some_and(|record| match record.literal {
                    Some(Literal::Switch(state)) => state.is_engaged(),
                    Some(Literal::Variant(_)) | None => {
                        record.safe_state == Some(SafeState::Engaged)
                    }
                })
        };
        let resolved: BTreeMap<&FlagKey, &'static str> = self
            .records
            .iter()
            .filter(|record| record.applicability.evaluates())
            .filter_map(|record| {
                let served = match &record.governed_by {
                    Some(switch) if engaged(switch) => record.default_variant,
                    Some(_) | None => record.variant(),
                };
                served.map(|variant| (&record.key, variant))
            })
            .collect();
        for record in &self.records {
            for invariant in &record.invariants {
                let (Some(variant), Some(other)) =
                    (resolved.get(&record.key), resolved.get(invariant.other()))
                else {
                    continue;
                };
                if !invariant.holds(variant, other) {
                    return Err(DeclaredError::Invariant {
                        rule: invariant.rule(),
                        flag: invariant.flag().clone(),
                        variant: invariant.variant(),
                        other: invariant.other().clone(),
                        other_variant: invariant.other_variant(),
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply(self, builder: &mut BaseBuilder) -> Result<(), DeclaredError> {
        for record in self.records {
            let recorded = match record.literal {
                Some(Literal::Variant(variant)) => builder.flag(&record.key, variant),
                Some(Literal::Switch(state)) => builder.switch(&record.key, state),
                None => Ok(()),
            };
            recorded.map_err(DeclaredError::Inconsistent)?;
            if record.applicability.outside_class() {
                builder
                    .outside_class(&record.key)
                    .map_err(DeclaredError::Inconsistent)?;
            }
            for variant in record.settings_absent {
                builder
                    .settings_absent(&record.key, variant)
                    .map_err(DeclaredError::Inconsistent)?;
            }
        }
        Ok(())
    }
}

fn retired(catalog: &Catalog, source: &SettingsSource) -> Result<(), DeclaredError> {
    for retired in catalog.retired() {
        if source.get(retired.name().as_str()).is_some() {
            return Err(DeclaredError::Retired {
                name: retired.name().clone(),
                migration_note: retired.migration_note().to_owned(),
            });
        }
    }
    Ok(())
}

// Check known and retired names first so a generic prefix error cannot hide a migration note.
fn unknown(catalog: &Catalog, source: &SettingsSource) -> Result<(), DeclaredError> {
    let known: Vec<SettingName> = catalog
        .declarations()
        .map(|declared| declared.setting_name())
        .chain(
            catalog
                .retired()
                .iter()
                .map(|retired| retired.name().clone()),
        )
        .collect();
    let allowed: Vec<&str> = known.iter().map(SettingName::as_str).collect();
    let prefix = catalog.prefix().as_str();
    source
        .select_environment(&allowed, &[prefix])
        .map(drop)
        .map_err(|_| DeclaredError::UnknownName {
            prefix: prefix.to_owned(),
        })
}
