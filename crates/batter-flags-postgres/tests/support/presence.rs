#![allow(dead_code, reason = "shared by independently compiled test targets")]
use batter_flags_core::{
    CatalogBuilder, CivilDate, Expiry, SafeState, SettingsPrefix, StaleRule, Toggle,
    low_level::{Base, BaseBuilder},
};
use batter_flags_postgres::*;
use std::time::Duration;

#[derive(Clone, Copy)]
pub enum Build {
    Base,
    Extended,
    Mode,
}

pub fn base_for(build: Build) -> Base {
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    let expiry = Expiry::on(CivilDate::new(2027, 3, 31).unwrap());
    match build {
        Build::Base | Build::Extended => {
            catalog
                .release_flag("fast_path", Toggle::Off, expiry)
                .declare()
                .unwrap();
        }
        Build::Mode => {
            catalog
                .mode_flag("fast_path", Toggle::Off)
                .declare()
                .unwrap();
        }
    }
    catalog
        .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
        .declare()
        .unwrap();
    if let Build::Extended = build {
        catalog
            .release_flag("checkout", Toggle::Off, expiry)
            .declare()
            .unwrap();
    }
    BaseBuilder::new(catalog.build(), serving).unwrap().finish()
}

pub fn process(
    store: &PooledStore,
    build: Build,
    label: &str,
    liveness: u64,
    retention: u64,
) -> ProcessPresence {
    let base = base_for(build);
    let labels = ProcessLabels {
        application: ProcessLabel::new("service").unwrap(),
        environment: ProcessLabel::new("hosted").unwrap(),
        build: ProcessLabel::new(label).unwrap(),
    };
    let cadence = Cadence::new(
        Duration::from_secs(liveness),
        Duration::from_secs(retention),
    )
    .unwrap();
    ProcessPresence::new(store, labels, &base, cadence)
}

pub fn report(snapshot: SnapshotReport) -> PresenceReport {
    PresenceReport {
        snapshot,
        held: KeySample::default(),
        floor_engaged: KeySample::default(),
    }
}

pub async fn until_silent() {
    tokio::time::sleep(Duration::from_millis(1_500)).await;
}
