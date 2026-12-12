#![allow(dead_code, reason = "shared support; each test crate uses part of it")]

use std::sync::Arc;

use batter_flags_core::{
    Catalog, CatalogBuilder, KillSwitch, ModeFlag, ProcessKind, ReleaseFlag, SafeState,
    SettingsPrefix, StaleRule, SwitchState, Toggle, Version,
    low_level::{Base, BaseBuilder, Candidate, CandidateRow, Snapshot},
};

use crate::fixtures::{Checkout, expiry};

pub struct Handles {
    pub serving: ProcessKind,
    pub worker: ProcessKind,
    pub checkout_halt: KillSwitch,
    pub export_halt: KillSwitch,
    pub new_checkout: ReleaseFlag<Toggle>,
    pub fast_path: ReleaseFlag<Toggle>,
    pub checkout_style: ModeFlag<Checkout>,
    pub debug_panel: ModeFlag<Toggle>,
    pub worker_mode: ModeFlag<Toggle>,
}

pub fn world() -> (Catalog, Handles) {
    let (mut builder, serving, development) = CatalogBuilder::new(
        SettingsPrefix::new("FLAG_").unwrap(),
        "serving",
        "development",
    )
    .unwrap();
    let worker = builder.process_kind("worker").unwrap();
    builder.environment_class("hosted").unwrap();
    let checkout_halt = builder
        .kill_switch(
            "checkout_halt",
            SafeState::Released,
            StaleRule::HoldLastKnown,
        )
        .declare()
        .unwrap();
    let export_halt = builder
        .kill_switch(
            "export_halt",
            SafeState::Engaged,
            StaleRule::EngageWhenStale,
        )
        .owned_only_by(&worker)
        .declare()
        .unwrap();
    let new_checkout = builder
        .release_flag("new_checkout", Toggle::Off, expiry())
        .owned_only_by(&serving)
        .pinned_by(&worker)
        .governed_by(&checkout_halt)
        .requires_settings(Toggle::On, &["PAYMENT_API_URL"])
        .declare()
        .unwrap();
    let fast_path = builder
        .release_flag("fast_path", Toggle::Off, expiry())
        .declare()
        .unwrap();
    let checkout_style = builder
        .mode_flag("checkout_style", Checkout::Classic)
        .declare()
        .unwrap();
    let debug_panel = builder
        .mode_flag("debug_panel", Toggle::Off)
        .only_in(&development)
        .declare()
        .unwrap();
    let worker_mode = builder
        .mode_flag("worker_mode", Toggle::Off)
        .owned_only_by(&worker)
        .declare()
        .unwrap();
    let catalog = builder.build();
    let handles = Handles {
        serving,
        worker,
        checkout_halt,
        export_halt,
        new_checkout,
        fast_path,
        checkout_style,
        debug_panel,
        worker_mode,
    };
    (catalog, handles)
}

#[derive(Clone, Copy, Debug)]
pub enum Literal<'a> {
    Flag(&'a str, &'a str),
    Switch(&'a str, SwitchState),
    SettingsAbsent(&'a str, &'a str),
    OutsideClass(&'a str),
}

pub fn base(catalog: Catalog, kind: &ProcessKind, literals: &[Literal<'_>]) -> Base {
    let mut builder = BaseBuilder::new(catalog, kind.clone()).unwrap();
    let key = |builder: &BaseBuilder, name: &str| {
        builder.catalog().declaration(name).unwrap().key().clone()
    };
    for literal in literals {
        match *literal {
            Literal::Flag(name, variant) => {
                let key = key(&builder, name);
                builder.flag(&key, variant).unwrap();
            }
            Literal::Switch(name, state) => {
                let key = key(&builder, name);
                builder.switch(&key, state).unwrap();
            }
            Literal::SettingsAbsent(name, variant) => {
                let key = key(&builder, name);
                builder.settings_absent(&key, variant).unwrap();
            }
            Literal::OutsideClass(name) => {
                let key = key(&builder, name);
                builder.outside_class(&key).unwrap();
            }
        }
    }
    builder.finish()
}

pub fn version(counter: u64) -> Version {
    Version::new(counter)
}

pub fn snapshot(
    base: &Base,
    at: u64,
    rows: impl IntoIterator<Item = CandidateRow>,
) -> Arc<Snapshot> {
    let scope = base.validation_scope();
    let candidate = Candidate::new(&scope, version(at)).rows(rows);
    Arc::new(Snapshot::validate(candidate).unwrap())
}

pub fn file_snapshot(
    base: &Base,
    at: u64,
    rows: impl IntoIterator<Item = CandidateRow>,
) -> Arc<Snapshot> {
    let scope = base.validation_scope();
    let candidate = Candidate::from_last_good_file(&scope, version(at)).rows(rows);
    Arc::new(Snapshot::validate(candidate).unwrap())
}

pub fn switch_row(switch: &KillSwitch, state: SwitchState, updated: u64) -> CandidateRow {
    CandidateRow::switch(switch, state, version(updated))
}

pub fn flag_row<F: batter_flags_core::Flag>(
    flag: &F,
    variant: F::Value,
    updated: u64,
) -> CandidateRow {
    CandidateRow::flag(flag, variant, version(updated))
}

pub fn undecodable_row(key: &str, kind: &str, value_type: &str, updated: u64) -> CandidateRow {
    CandidateRow::new(
        key,
        kind,
        value_type,
        version(updated),
        r#"{"encoding":2,"variant":"on"}"#,
    )
}
