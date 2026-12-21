#![allow(dead_code, reason = "shared support; each test crate uses part of it")]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]

use batter_core::settings::SettingsSource;
use batter_flags::{
    core::{
        Catalog, CatalogBuilder, CivilDate, EnvironmentClass, Expiry, FlagValue, KillSwitch,
        ModeFlag, ProcessKind, ReleaseFlag, SafeState, SettingsPrefix, StaleRule, Toggle,
    },
    declared::{self, DeclaredError, Resolved},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Checkout {
    Classic,
    Express,
}

impl FlagValue for Checkout {
    const VARIANTS: &'static [&'static str] = &["classic", "express"];

    fn variant(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Express => "express",
        }
    }

    fn from_variant(variant: &str) -> Option<Self> {
        match variant {
            "classic" => Some(Self::Classic),
            "express" => Some(Self::Express),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Handles {
    pub serving: ProcessKind,
    pub worker: ProcessKind,
    pub development: EnvironmentClass,
    pub hosted: EnvironmentClass,
    pub checkout_halt: KillSwitch,
    pub export_halt: KillSwitch,
    pub new_checkout: ReleaseFlag<Toggle>,
    pub fast_path: ReleaseFlag<Toggle>,
    pub checkout_style: ModeFlag<Checkout>,
    pub region_lock: ModeFlag<Toggle>,
    pub debug_panel: ModeFlag<Toggle>,
    pub worker_mode: ModeFlag<Toggle>,
    pub worker_region: ModeFlag<Toggle>,
    pub dev_tools: ModeFlag<Toggle>,
}

pub fn expiry() -> Expiry {
    Expiry::on(CivilDate::new(2027, 3, 31).unwrap())
}

pub fn today() -> CivilDate {
    CivilDate::new(2026, 11, 5).unwrap()
}

fn declare_relationships(builder: &mut CatalogBuilder, worker: &ProcessKind) {
    let ledger_v2 = builder
        .mode_flag("ledger_v2", Toggle::Off)
        .declare()
        .unwrap();
    let ledger_audit = builder
        .mode_flag("ledger_audit", Toggle::Off)
        .declare()
        .unwrap();
    let legacy_export = builder
        .mode_flag("legacy_export", Toggle::Off)
        .declare()
        .unwrap();
    let bulk_export = builder
        .mode_flag("bulk_export", Toggle::Off)
        .declare()
        .unwrap();
    let sync_in = builder.mode_flag("sync_in", Toggle::Off).declare().unwrap();
    let sync_out = builder
        .mode_flag("sync_out", Toggle::Off)
        .declare()
        .unwrap();
    let worker_sync = builder
        .mode_flag("worker_sync", Toggle::Off)
        .owned_only_by(worker)
        .declare()
        .unwrap();
    builder
        .requires(&ledger_v2, Toggle::On, &ledger_audit, Toggle::On)
        .unwrap();
    builder
        .requires(&ledger_v2, Toggle::On, &worker_sync, Toggle::On)
        .unwrap();
    builder
        .conflicts(&legacy_export, Toggle::On, &bulk_export, Toggle::On)
        .unwrap();
    builder.both_or_none(&sync_in, &sync_out).unwrap();
    builder
        .retired("FLAG_OLD_CHECKOUT", "use FLAG_NEW_CHECKOUT instead")
        .unwrap();
    builder
        .retired("LEGACY_FEATURE_SWITCH", "removed; set FLAG_FAST_PATH")
        .unwrap();
}

pub fn world() -> (Catalog, Handles) {
    let (mut builder, serving, development) = CatalogBuilder::new(
        SettingsPrefix::new("FLAG_").unwrap(),
        "serving",
        "development",
    )
    .unwrap();
    let worker = builder.process_kind("worker").unwrap();
    let hosted = builder.environment_class("hosted").unwrap();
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
        .requires_settings(Toggle::On, &["PAYMENT_API_URL", "PAYMENT_API_REGION"])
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
    let region_lock = builder
        .mode_flag("region_lock", Toggle::Off)
        .required()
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
    let worker_region = builder
        .mode_flag("worker_region", Toggle::Off)
        .owned_only_by(&worker)
        .required()
        .declare()
        .unwrap();
    let dev_tools = builder
        .mode_flag("dev_tools", Toggle::Off)
        .only_in(&development)
        .required()
        .declare()
        .unwrap();
    declare_relationships(&mut builder, &worker);
    let catalog = builder.build();
    let handles = Handles {
        serving,
        worker,
        development,
        hosted,
        checkout_halt,
        export_halt,
        new_checkout,
        fast_path,
        checkout_style,
        region_lock,
        debug_panel,
        worker_mode,
        worker_region,
        dev_tools,
    };
    (catalog, handles)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum As {
    ServingHosted,
    ServingDevelopment,
    WorkerHosted,
}

pub fn required(process: As) -> Vec<(&'static str, &'static str)> {
    let mut required = vec![("FLAG_REGION_LOCK", "off")];
    if process == As::WorkerHosted {
        required.push(("FLAG_WORKER_REGION", "off"));
    }
    if process == As::ServingDevelopment {
        required.push(("FLAG_DEV_TOOLS", "off"));
    }
    required
}

pub fn source_over(base: &[(&str, &str)], pairs: &[(&str, &str)]) -> SettingsSource {
    let mut merged: Vec<(&str, &str)> = base.to_vec();
    for (name, value) in pairs {
        merged.retain(|(existing, _)| existing != name);
        merged.push((name, value));
    }
    SettingsSource::from_pairs(
        merged
            .into_iter()
            .map(|(name, value)| (name.into(), value.into())),
    )
    .unwrap()
}

pub fn resolve_as(
    process: As,
    pairs: &[(&str, &str)],
) -> Result<(Resolved, Handles), DeclaredError> {
    let (catalog, h) = world();
    let (kind, class) = match process {
        As::ServingHosted => (h.serving.clone(), h.hosted.clone()),
        As::ServingDevelopment => (h.serving.clone(), h.development.clone()),
        As::WorkerHosted => (h.worker.clone(), h.hosted.clone()),
    };
    let source = source_over(&required(process), pairs);
    declared::resolve(catalog, &source, kind, class, today()).map(|resolved| (resolved, h))
}

pub fn resolve_serving(pairs: &[(&str, &str)]) -> Result<(Resolved, Handles), DeclaredError> {
    resolve_as(As::ServingHosted, pairs)
}

pub fn resolve_worker(pairs: &[(&str, &str)]) -> Result<(Resolved, Handles), DeclaredError> {
    resolve_as(As::WorkerHosted, pairs)
}

pub fn resolve_development(pairs: &[(&str, &str)]) -> Result<(Resolved, Handles), DeclaredError> {
    resolve_as(As::ServingDevelopment, pairs)
}
