//! Write-side invariants for running catalogs on PostgreSQL 18.
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "independent contract assertions"
)]
#[path = "support/fixture.rs"]
mod fixture;
#[path = "support/presence.rs"]
mod support;
#[path = "relations/transitions.rs"]
mod transitions;
use batter_flags_core::{
    CatalogBuilder, CivilDate, Expiry, InvariantRule, SafeState, SettingsPrefix, StaleRule,
    SwitchState, Toggle,
    low_level::{Base, BaseBuilder},
};
use batter_flags_postgres::*;
use fixture::*;
use std::time::Duration;
use support::report;

async fn declarer_with(f: &Fixture, liveness: u64) -> ProcessPresence {
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    let worker = catalog.process_kind("worker").unwrap();
    let expiry = Expiry::on(CivilDate::new(2027, 3, 31).unwrap());
    let mut toggle = |key: &str| catalog.mode_flag(key, Toggle::Off).declare().unwrap();
    let ledger_v2 = toggle("ledger_v2");
    let ledger_audit = toggle("ledger_audit");
    let stage_three = toggle("stage_three");
    let fast_lane = toggle("fast_lane");
    let slow_lane = toggle("slow_lane");
    let pair_a = toggle("pair_a");
    let pair_b = toggle("pair_b");
    let checkout_report = toggle("checkout_report");
    let serving_side = catalog
        .mode_flag("serving_side", Toggle::Off)
        .owned_only_by(&serving)
        .declare()
        .unwrap();
    let worker_side = catalog
        .mode_flag("worker_side", Toggle::Off)
        .owned_only_by(&worker)
        .declare()
        .unwrap();
    let halt = catalog
        .kill_switch(
            "checkout_halt",
            SafeState::Released,
            StaleRule::HoldLastKnown,
        )
        .declare()
        .unwrap();
    let gate = catalog
        .kill_switch("gate_halt", SafeState::Engaged, StaleRule::HoldLastKnown)
        .declare()
        .unwrap();
    let new_checkout = catalog
        .release_flag("new_checkout", Toggle::Off, expiry)
        .governed_by(&halt)
        .declare()
        .unwrap();
    catalog
        .release_flag("gated", Toggle::Off, expiry)
        .governed_by(&gate)
        .declare()
        .unwrap();
    catalog
        .requires(&ledger_v2, Toggle::On, &ledger_audit, Toggle::On)
        .unwrap();
    catalog
        .requires(&stage_three, Toggle::On, &ledger_v2, Toggle::On)
        .unwrap();
    catalog
        .requires(&checkout_report, Toggle::On, &new_checkout, Toggle::On)
        .unwrap();
    catalog
        .conflicts(&fast_lane, Toggle::On, &slow_lane, Toggle::On)
        .unwrap();
    catalog.both_or_none(&pair_a, &pair_b).unwrap();
    catalog
        .requires(&serving_side, Toggle::On, &worker_side, Toggle::On)
        .unwrap();
    let base = BaseBuilder::new(catalog.build(), serving).unwrap().finish();
    publish(f, &base, "relations", liveness).await
}

async fn publish(f: &Fixture, base: &Base, build: &str, liveness: u64) -> ProcessPresence {
    let labels = ProcessLabels {
        application: ProcessLabel::new("service").unwrap(),
        environment: ProcessLabel::new("hosted").unwrap(),
        build: ProcessLabel::new(build).unwrap(),
    };
    let cadence = Cadence::new(Duration::from_secs(liveness), Duration::from_secs(600)).unwrap();
    let mut process = ProcessPresence::new(&f.store, labels, base, cadence);
    process
        .heartbeat(&report(SnapshotReport::NotLoaded), deadline())
        .await
        .unwrap();
    process
}

async fn declarer(f: &Fixture) -> ProcessPresence {
    declarer_with(f, 60).await
}

async fn submit(f: &Fixture, write: Write, invariants: InvariantPolicy) -> WriteOutcome {
    let (_keep, interrupt) = tokio::sync::oneshot::channel();
    f.store
        .submit(
            Request::Write(write),
            WritePolicy {
                invariants,
                ..WritePolicy::STRICT
            },
            deadline(),
            interrupt,
        )
        .await
        .unwrap()
}

async fn strict(f: &Fixture, name: &str, variant: &str) -> WriteOutcome {
    submit(f, set(name, variant, None), InvariantPolicy::RefuseUnmet).await
}

fn unmet(
    held: &str,
    rule: InvariantRule,
    (flag, variant): (&str, &str),
    (other, other_variant): (&str, &str),
    basis: Basis,
) -> UnmetInvariant {
    UnmetInvariant {
        held: key(held),
        rule,
        flag: key(flag),
        variant: variant.into(),
        other: key(other),
        other_variant: other_variant.into(),
        basis,
    }
}

fn ledger(basis: Basis) -> UnmetInvariant {
    unmet(
        "ledger_v2",
        InvariantRule::Requires,
        ("ledger_v2", "on"),
        ("ledger_audit", "on"),
        basis,
    )
}

fn refused_for(outcome: &WriteOutcome) -> &[UnmetInvariant] {
    match outcome {
        WriteOutcome::Refused(Refusal::InvariantUnmet { unmet }) => unmet,
        other => panic!("expected an invariant refusal, got {other:?}"),
    }
}

fn deferral(outcome: &WriteOutcome) -> &Deferral {
    match outcome {
        WriteOutcome::Written { deferral, .. } => deferral,
        other => panic!("expected a write, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_dependent_is_refused_until_what_it_requires_is_stored() {
    let f = Fixture::migrated().await;
    let _process = declarer(&f).await;
    let head = f.head().await;
    let refused = strict(&f, "ledger_v2", "on").await;
    assert_eq!(refused_for(&refused), [ledger(Basis::CodeDefault)]);
    assert_eq!(f.head().await, head, "a refusal rolls the counter back");
    assert_eq!(
        *deferral(&strict(&f, "ledger_audit", "on").await),
        Deferral::default()
    );
    assert_eq!(
        *deferral(&strict(&f, "ledger_v2", "on").await),
        Deferral::default()
    );
    let withdrawn = strict(&f, "ledger_audit", "off").await;
    assert_eq!(refused_for(&withdrawn), [ledger(Basis::StoredRows)]);
    let accepted = f
        .store
        .write(set("ledger_audit", "off", None), deadline())
        .await
        .unwrap();
    assert_eq!(deferral(&accepted).unmet, [ledger(Basis::StoredRows)]);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_hold_that_cascades_is_refused_where_it_would_newly_hold() {
    let f = Fixture::migrated().await;
    let _process = declarer(&f).await;
    let first = submit(
        &f,
        set("ledger_v2", "on", None),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert_eq!(deferral(&first).unmet, [ledger(Basis::CodeDefault)]);
    let cascaded = strict(&f, "stage_three", "on").await;
    let stage = unmet(
        "stage_three",
        InvariantRule::Requires,
        ("stage_three", "on"),
        ("ledger_v2", "on"),
        Basis::CodeDefault,
    );
    assert_eq!(refused_for(&cascaded), std::slice::from_ref(&stage));
    assert_eq!(
        *deferral(&strict(&f, "ledger_audit", "on").await),
        Deferral::default()
    );
    assert_eq!(
        *deferral(&strict(&f, "stage_three", "on").await),
        Deferral::default()
    );
    let withdrawn = submit(
        &f,
        set("ledger_audit", "off", None),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert_eq!(
        deferral(&withdrawn).unmet,
        [ledger(Basis::StoredRows), stage]
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_counterpart_row_readers_cannot_decode_is_judged_at_its_code_default() {
    let f = Fixture::migrated().await;
    let _process = declarer(&f).await;
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::raw_sql("SELECT set_config('batter_flags.actor','fixture',true),set_config('batter_flags.reason','newer encoding',true),set_config('batter_flags.guard','unconditional',true); UPDATE flags.flag_control SET version=version+1;")
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO flags.flag_state(name,kind,value_type,state,created_version,updated_version) VALUES ('ledger_audit','mode','toggle',jsonb_build_object('encoding',2,'payload',(repeat('[',150) || '0' || repeat(']',150))::jsonb),1,1)")
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let refused = strict(&f, "ledger_v2", "on").await;
    assert_eq!(refused_for(&refused), [ledger(Basis::CodeDefault)]);
    assert!(matches!(
        strict(&f, "ledger_audit", "on").await,
        WriteOutcome::Refused(Refusal::UnknownRowEncoding)
    ));
    let emergency = submit(
        &f,
        Write::kill(key("checkout_halt"), SwitchState::Engaged, change(None)),
        InvariantPolicy::RefuseUnmet,
    )
    .await;
    assert!(
        matches!(emergency, WriteOutcome::Written { .. }),
        "{emergency:?}"
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn conflicts_and_both_or_none_pairs_need_an_accepted_hold_or_the_right_order() {
    let f = Fixture::migrated().await;
    let _process = declarer(&f).await;
    let conflict = unmet(
        "fast_lane",
        InvariantRule::Conflicts,
        ("fast_lane", "on"),
        ("slow_lane", "on"),
        Basis::StoredRows,
    );
    assert_eq!(
        *deferral(&strict(&f, "slow_lane", "on").await),
        Deferral::default()
    );
    assert_eq!(
        refused_for(&strict(&f, "fast_lane", "on").await),
        std::slice::from_ref(&conflict)
    );
    let held = submit(
        &f,
        set("fast_lane", "on", None),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert_eq!(deferral(&held).unmet, [conflict]);

    let pair = unmet(
        "pair_a",
        InvariantRule::BothOrNone,
        ("pair_a", "on"),
        ("pair_b", "on"),
        Basis::CodeDefault,
    );
    assert_eq!(
        refused_for(&strict(&f, "pair_a", "on").await),
        std::slice::from_ref(&pair)
    );
    let first = submit(&f, set("pair_a", "on", None), InvariantPolicy::AcceptHeld).await;
    assert_eq!(deferral(&first).unmet, [pair]);
    assert_eq!(
        *deferral(&strict(&f, "pair_b", "on").await),
        Deferral::default()
    );

    assert_eq!(
        *deferral(&strict(&f, "serving_side", "on").await),
        Deferral::default()
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn only_running_declarers_are_judged_and_a_silent_ones_holds_are_still_reported() {
    let f = Fixture::migrated().await;
    let process = declarer(&f).await;
    process.stop(deadline()).await.unwrap();
    let written = strict(&f, "ledger_v2", "on").await;
    assert!(
        matches!(&written, WriteOutcome::WrittenUndeclared { deferral, .. } if *deferral == Deferral::default()),
        "{written:?}"
    );
    let _silent = declarer_with(&f, 1).await;
    support::until_silent().await;
    assert_eq!(
        refused_for(&strict(&f, "stage_three", "on").await).len(),
        1,
        "a Silent declarer may still serve"
    );
    let accepted = submit(
        &f,
        set("stage_three", "on", None),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert!(
        matches!(&accepted, WriteOutcome::WrittenUndeclared { deferral, .. } if deferral.unmet.len() == 1),
        "{accepted:?}"
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_governed_flag_reports_its_engaged_switch_and_a_kill_switch_is_never_refused() {
    let f = Fixture::migrated().await;
    let _process = declarer(&f).await;
    let kill = |name: &str, state| Write::kill(key(name), state, change(None));
    assert_eq!(
        deferral(&strict(&f, "gated", "on").await).overridden_by,
        [key("gate_halt")]
    );
    let released = submit(
        &f,
        kill("gate_halt", SwitchState::Released),
        InvariantPolicy::RefuseUnmet,
    )
    .await;
    assert_eq!(*deferral(&released), Deferral::default());
    assert_eq!(
        *deferral(&strict(&f, "gated", "off").await),
        Deferral::default()
    );
    assert_eq!(
        *deferral(&strict(&f, "gated", "on").await),
        Deferral::default()
    );

    assert_eq!(
        *deferral(&strict(&f, "new_checkout", "on").await),
        Deferral::default()
    );
    assert_eq!(
        *deferral(&strict(&f, "checkout_report", "on").await),
        Deferral::default()
    );
    let engaged = submit(
        &f,
        kill("checkout_halt", SwitchState::Engaged),
        InvariantPolicy::RefuseUnmet,
    )
    .await;
    assert_eq!(
        deferral(&engaged).unmet,
        [unmet(
            "checkout_report",
            InvariantRule::Requires,
            ("checkout_report", "on"),
            ("new_checkout", "on"),
            Basis::CodeDefault,
        )]
    );
    assert_eq!(
        deferral(&strict(&f, "new_checkout", "off").await).overridden_by,
        []
    );
    assert_eq!(
        deferral(&strict(&f, "new_checkout", "on").await).overridden_by,
        [key("checkout_halt")]
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_governor_readers_hold_is_judged_both_engaged_and_released() {
    held_governor(r#"{"encoding":2,"switch":"engaged"}"#).await;
    held_governor(r#"{"encoding":1,"switch":{"$serde_json::private::RawValue":"\"released\""} }"#)
        .await;
}

async fn held_governor(state: &str) {
    let f = Fixture::migrated().await;
    let _process = declarer(&f).await;
    assert_eq!(
        *deferral(&strict(&f, "new_checkout", "on").await),
        Deferral::default()
    );
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::raw_sql("SELECT set_config('batter_flags.actor','fixture',true),set_config('batter_flags.reason','newer encoding',true),set_config('batter_flags.guard','unconditional',true); UPDATE flags.flag_control SET version=version+1;")
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO flags.flag_state(name,kind,value_type,state,created_version,updated_version) SELECT 'checkout_halt','switch','switch',$1::text::jsonb,version,version FROM flags.flag_control")
        .bind(state).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let refused = strict(&f, "checkout_report", "on").await;
    assert_eq!(
        refused_for(&refused),
        [unmet(
            "checkout_report",
            InvariantRule::Requires,
            ("checkout_report", "on"),
            ("new_checkout", "on"),
            Basis::CodeDefault,
        )]
    );
    let rewritten = strict(&f, "new_checkout", "off").await;
    assert_eq!(*deferral(&rewritten), Deferral::default());
    let on = strict(&f, "new_checkout", "on").await;
    assert_eq!(deferral(&on).overridden_by, [key("checkout_halt")]);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn independently_held_governors_are_judged_in_every_combination() {
    let f = Fixture::migrated().await;
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    let expiry = Expiry::on(CivilDate::new(2027, 3, 31).unwrap());
    let mut governed = |flag: &str, switch: &str| {
        let switch = catalog
            .kill_switch(switch, SafeState::Released, StaleRule::HoldLastKnown)
            .declare()
            .unwrap();
        catalog
            .release_flag(flag, Toggle::Off, expiry)
            .governed_by(&switch)
            .declare()
            .unwrap()
    };
    let pair_x = governed("pair_x", "halt_x");
    let pair_y = governed("pair_y", "halt_y");
    catalog.both_or_none(&pair_x, &pair_y).unwrap();
    let base = BaseBuilder::new(catalog.build(), serving).unwrap().finish();
    let _process = publish(&f, &base, "pairs", 60).await;
    let _ = submit(&f, set("pair_x", "on", None), InvariantPolicy::AcceptHeld).await;
    f.unreadable_switch("halt_x").await;
    f.unreadable_switch("halt_y").await;
    let refused = strict(&f, "pair_y", "on").await;
    assert_eq!(
        refused_for(&refused),
        [unmet(
            "pair_y",
            InvariantRule::BothOrNone,
            ("pair_x", "on"),
            ("pair_y", "on"),
            Basis::CodeDefault,
        )]
    );
    f.close().await;
}
