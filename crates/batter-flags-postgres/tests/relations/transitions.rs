use super::*;
use batter_flags_core::FlagValue;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Delivery {
    Economy,
    Express,
    Priority,
}

impl FlagValue for Delivery {
    const VARIANTS: &'static [&'static str] = &["economy", "express", "priority"];

    fn variant(self) -> &'static str {
        match self {
            Self::Economy => "economy",
            Self::Express => "express",
            Self::Priority => "priority",
        }
    }

    fn from_variant(variant: &str) -> Option<Self> {
        match variant {
            "economy" => Some(Self::Economy),
            "express" => Some(Self::Express),
            "priority" => Some(Self::Priority),
            _ => None,
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn changing_a_held_flag_to_another_held_variant_requires_acceptance() {
    let f = Fixture::migrated().await;
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    let delivery = catalog
        .mode_flag("delivery", Delivery::Economy)
        .declare()
        .unwrap();
    let tracking = catalog
        .mode_flag("tracking", Toggle::Off)
        .declare()
        .unwrap();
    for variant in [Delivery::Express, Delivery::Priority] {
        catalog
            .requires(&delivery, variant, &tracking, Toggle::On)
            .unwrap();
    }
    let base = BaseBuilder::new(catalog.build(), serving).unwrap().finish();
    let _process = publish(&f, &base, "delivery", 60).await;
    let hold = |variant| {
        unmet(
            "delivery",
            InvariantRule::Requires,
            ("delivery", variant),
            ("tracking", "on"),
            Basis::CodeDefault,
        )
    };
    let first = submit(
        &f,
        set("delivery", "express", None),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert_eq!(deferral(&first).unmet, [hold("express")]);
    let revision = f.revision("delivery").await;
    let head = f.head().await;
    let refused = strict(&f, "delivery", "priority").await;
    assert_eq!(refused_for(&refused), [hold("priority")]);
    assert_eq!(f.head().await, head);
    assert_eq!(f.revision("delivery").await, revision);

    let accepted = submit(
        &f,
        set("delivery", "priority", Some(revision)),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert_eq!(deferral(&accepted).unmet, [hold("priority")]);
    let listing = f.store.key(&key("delivery"), deadline()).await.unwrap();
    assert!(matches!(listing.stored, Stored::Active(row) if row.value()["variant"] == "priority"));
    f.close().await;
}

async fn archive_after_stop(f: &Fixture, process: ProcessPresence, name: &str) {
    process.stop(deadline()).await.unwrap();
    let result = f
        .store
        .archive(Archive::new(key(name), change(None)), deadline())
        .await
        .unwrap();
    assert!(
        matches!(result, WriteOutcome::WrittenUndeclared { .. }),
        "{result:?}"
    );
}

async fn strict_restore(f: &Fixture, name: &str) -> WriteOutcome {
    let (_keep, interrupt) = tokio::sync::oneshot::channel();
    let restore = Request::Restore(Archive::new(key(name), change(None)));
    f.store
        .submit(restore, WritePolicy::STRICT, deadline(), interrupt)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn restoring_a_flag_checks_the_returning_declarers_dependency() {
    let f = Fixture::migrated().await;
    let process = declarer(&f).await;
    let written = submit(
        &f,
        set("ledger_v2", "on", None),
        InvariantPolicy::AcceptHeld,
    )
    .await;
    assert_eq!(deferral(&written).unmet, [ledger(Basis::CodeDefault)]);
    archive_after_stop(&f, process, "ledger_v2").await;
    let _returning = declarer(&f).await;
    let head = f.head().await;
    let revision = f.revision("ledger_v2").await;
    let refused = strict_restore(&f, "ledger_v2").await;
    assert_eq!(refused_for(&refused), [ledger(Basis::CodeDefault)]);
    assert_eq!(f.head().await, head);
    let listing = f.store.key(&key("ledger_v2"), deadline()).await.unwrap();
    assert_eq!(listing.revision, revision);
    assert!(matches!(listing.stored, Stored::Archived(row) if row.value()["variant"] == "on"));

    assert_eq!(
        *deferral(&strict(&f, "ledger_audit", "on").await),
        Deferral::default()
    );
    assert_eq!(
        *deferral(&strict_restore(&f, "ledger_v2").await),
        Deferral::default()
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn restoring_an_engaged_switch_reports_the_hold_without_refusing() {
    let f = Fixture::migrated().await;
    let process = declarer(&f).await;
    let kill = Write::kill(key("checkout_halt"), SwitchState::Engaged, change(None));
    let written = submit(&f, kill, InvariantPolicy::RefuseUnmet).await;
    assert_eq!(*deferral(&written), Deferral::default());
    archive_after_stop(&f, process, "checkout_halt").await;
    let _returning = declarer(&f).await;
    for flag in ["new_checkout", "checkout_report"] {
        assert_eq!(
            *deferral(&strict(&f, flag, "on").await),
            Deferral::default()
        );
    }
    let restored = strict_restore(&f, "checkout_halt").await;
    assert_eq!(
        deferral(&restored).unmet,
        [unmet(
            "checkout_report",
            InvariantRule::Requires,
            ("checkout_report", "on"),
            ("new_checkout", "on"),
            Basis::CodeDefault,
        )]
    );
    let listing = f
        .store
        .key(&key("checkout_halt"), deadline())
        .await
        .unwrap();
    assert!(matches!(listing.stored, Stored::Active(row) if row.value()["switch"] == "engaged"));
    f.close().await;
}
