//! Publication and replacement of immutable snapshot records.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/world.rs"]
mod world;

use std::sync::Arc;

use batter_flags_core::{
    CatalogBuilder, Freshness, Layer, PrePublication, SafeState, SettingsPrefix, Source, StaleRule,
    SwitchState, Toggle,
    low_level::{
        Base, Candidate, CandidateRow, Disposition, Publisher, Record, Refusal, Restored,
        SnapshotRejection, Standing, ViewError,
    },
};
use world::{base, flag_row, snapshot, switch_row, undecodable_row, version, world};

const MAX_AGE: u64 = 60;

fn recent(now: u64) -> impl Fn(&u64) -> bool {
    move |origin| now - origin <= MAX_AGE
}

fn read(base: &Base, at: u64, rows: impl IntoIterator<Item = CandidateRow>) -> Candidate {
    Candidate::new(&base.validation_scope(), version(at)).rows(rows)
}

fn serving(base: &Base, rows: impl IntoIterator<Item = CandidateRow>) -> Publisher<u64> {
    let mut publisher = Publisher::new(&base.validation_scope(), 0);
    assert_eq!(
        publisher.judge(read(base, 5, rows)).publish(100),
        Disposition::Applied
    );
    publisher
}

fn published(publisher: &Publisher<u64>) -> &batter_flags_core::low_level::Published<u64> {
    match publisher.record() {
        Record::Published(published) => published,
        Record::Unpublished(_) => panic!("nothing is published"),
    }
}

#[test]
fn a_publisher_and_its_record_cross_threads() {
    fn shareable<T: Send + Sync + 'static>() {}
    shareable::<Publisher<u64>>();
    shareable::<Record<u64>>();
}

#[test]
fn before_any_publication_views_are_not_loaded_and_age_from_registration() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let publisher = Publisher::new(&base.validation_scope(), 10);
    let record = publisher.record();
    assert!(matches!(record, Record::Unpublished(_)));
    assert_eq!(record.standing(), Standing::Unpublished);
    assert_eq!((*record.age_origin(), record.last_refusal()), (10, None));
    assert!(record.snapshot().is_none());

    let early = base
        .record_view(record, PrePublication::ServeDefaults, recent(50))
        .unwrap();
    assert_eq!(early.freshness(), Freshness::Fresh);
    assert!(matches!(early.source(), Source::NotLoaded { .. }));
    let late = base
        .record_view(record, PrePublication::ServeDefaults, recent(200))
        .unwrap();
    assert_eq!(late.freshness(), Freshness::Stale);
}

#[test]
fn a_foreign_registration_cannot_refresh_an_unpublished_base() {
    let setup = || {
        let (mut catalog, serving, _) =
            CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted")
                .unwrap();
        let halt = catalog
            .kill_switch("halt", SafeState::Released, StaleRule::EngageWhenStale)
            .declare()
            .unwrap();
        (base(catalog.build(), &serving, &[]), halt)
    };
    let (stale, halt) = setup();
    let (fresh, other_halt) = setup();
    let original = Publisher::new(&stale.validation_scope(), 1);
    let scope = fresh.validation_scope();
    let mut other = Publisher::new(&scope, 100);
    let initial = other.record().clone();
    assert_eq!(
        other.judge(read(&stale, 1, [])).publish(110),
        Disposition::Refused(Refusal::Rejected(SnapshotRejection::ForeignScope))
    );
    let row = switch_row(&other_halt, SwitchState::Released, 1);
    let (restored, result) = Publisher::restore(&scope, 100, version(1), [row.clone(), row]);
    assert!(matches!(result, Restored::Rejected(_)));

    let defaults = PrePublication::ServeDefaults;
    let local = stale
        .record_view(original.record(), defaults, recent(120))
        .unwrap();
    assert_eq!(local.switch(&halt).value(), SwitchState::Engaged);
    for record in [&initial, other.record(), restored.record()] {
        let own = fresh.record_view(record, defaults, recent(120)).unwrap();
        assert_eq!(own.switch(&other_halt).value(), SwitchState::Released);
        for policy in [defaults, PrePublication::Unready] {
            assert_eq!(
                stale.record_view(record, policy, recent(120)).unwrap_err(),
                ViewError::ForeignSnapshot
            );
        }
    }
}

#[test]
fn a_restored_file_ages_from_registration_and_confirms_nothing() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let (publisher, restored) = Publisher::restore(
        &base.validation_scope(),
        10,
        version(100),
        [flag_row(&h.fast_path, Toggle::On, 99)],
    );
    assert_eq!(restored, Restored::Published);
    let first = published(&publisher);
    assert_eq!(
        first.standing(),
        Standing::Persisted {
            version: version(100)
        }
    );
    assert_eq!((*first.age_origin(), first.last_refusal()), (10, None));
    let early = base
        .record_view(publisher.record(), PrePublication::Unready, recent(50))
        .unwrap();
    assert_eq!(early.freshness(), Freshness::Fresh);
    assert_eq!(
        early.source(),
        Source::PersistedFile {
            version: version(100)
        }
    );
    let late = base.published_view(first, recent(200)).unwrap();
    assert_eq!(late.freshness(), Freshness::Stale);
}

#[test]
fn a_corrupt_file_publishes_nothing_and_its_refusal_is_recorded() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let row = flag_row(&h.fast_path, Toggle::On, 99);
    let (publisher, restored) = Publisher::restore(
        &base.validation_scope(),
        10,
        version(100),
        [row.clone(), row],
    );
    let rejection = SnapshotRejection::DuplicateKey { row: 1 };
    assert_eq!(restored, Restored::Rejected(rejection));
    let record = publisher.record();
    assert!(matches!(record, Record::Unpublished(_)));
    assert_eq!(record.last_refusal(), Some(Refusal::Rejected(rejection)));
    assert_eq!(*record.age_origin(), 10);
}

#[test]
fn the_first_control_plane_read_replaces_the_file_at_any_version_and_renews_age() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let rows = || [flag_row(&h.fast_path, Toggle::On, 4)];
    let (mut publisher, _) = Publisher::restore(&base.validation_scope(), 10, version(100), rows());
    let file = publisher.record().clone();

    assert_eq!(
        publisher.judge(read(&base, 5, rows())).publish(90),
        Disposition::Applied
    );
    let applied = published(&publisher);
    assert_eq!(*applied.age_origin(), 90, "the read's own evidence");
    assert!(matches!(
        applied.standing(),
        Standing::ControlPlane { version: applied_at, digest }
            if applied_at == version(5) && digest == applied.snapshot().digest()
    ));
    let view = base.published_view(applied, recent(120)).unwrap();
    assert_eq!(view.freshness(), Freshness::Fresh);
    assert!(matches!(view.source(), Source::ControlPlane { version: at, .. } if at == version(5)));
    assert_eq!(*file.age_origin(), 10);
}

#[test]
fn a_confirming_read_renews_age_and_keeps_the_snapshot_it_confirmed() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let rows = || [flag_row(&h.fast_path, Toggle::On, 4)];
    let mut publisher = serving(&base, rows());
    let before = Arc::clone(published(&publisher).snapshot());

    assert_eq!(
        publisher.judge(read(&base, 5, rows())).publish(150),
        Disposition::Confirmed
    );
    let confirmed = published(&publisher);
    assert!(Arc::ptr_eq(&before, confirmed.snapshot()));
    assert_eq!(*confirmed.age_origin(), 150);
}

#[test]
fn a_refused_read_changes_nothing_but_the_recorded_refusal() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let rows = |on: Toggle| [flag_row(&h.fast_path, on, 4)];
    let scope = base.validation_scope();
    let refusals = [
        (
            read(&base, 4, rows(Toggle::On)),
            Refusal::Regressed {
                applied: version(5),
                observed: version(4),
            },
        ),
        (
            read(&base, 5, rows(Toggle::Off)),
            Refusal::DigestDrift {
                version: version(5),
            },
        ),
        (
            Candidate::from_last_good_file(&scope, version(9)).rows(rows(Toggle::On)),
            Refusal::FileAfterPublication,
        ),
        (
            Candidate::new(&scope, version(6))
                .rows(rows(Toggle::On))
                .rows(rows(Toggle::On)),
            Refusal::Rejected(SnapshotRejection::DuplicateKey { row: 1 }),
        ),
    ];
    for (candidate, refusal) in refusals {
        let mut publisher = serving(&base, rows(Toggle::On));
        let before = published(&publisher).clone();
        assert_eq!(
            publisher.judge(candidate).publish(200),
            Disposition::Refused(refusal)
        );
        let record = published(&publisher);
        assert_eq!(record.last_refusal(), Some(refusal));
        assert!(Arc::ptr_eq(record.snapshot(), before.snapshot()));
        assert_eq!(
            *record.age_origin(),
            100,
            "nothing was confirmed: {refusal:?}"
        );
        assert_eq!(record.standing(), before.standing());
        assert_eq!(
            before.last_refusal(),
            None,
            "a record handed out is unchanged"
        );
    }
}

#[test]
fn a_regressed_read_is_refused_before_its_rows_are_judged() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let mut publisher = serving(&base, [flag_row(&h.fast_path, Toggle::On, 4)]);
    let row = flag_row(&h.fast_path, Toggle::Off, 3);
    assert_eq!(
        publisher
            .judge(read(&base, 4, [row.clone(), row]))
            .publish(200),
        Disposition::Refused(Refusal::Regressed {
            applied: version(5),
            observed: version(4),
        })
    );
}

#[test]
fn a_refusal_clears_only_through_a_publication_or_a_confirming_read() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let rows = |on: Toggle| [flag_row(&h.fast_path, on, 4)];
    let mut publisher = serving(&base, rows(Toggle::On));
    let _ = publisher
        .judge(read(&base, 4, rows(Toggle::On)))
        .publish(110);

    let _ = publisher
        .judge(read(&base, 5, rows(Toggle::Off)))
        .publish(120);
    assert_eq!(
        publisher.record().last_refusal(),
        Some(Refusal::DigestDrift {
            version: version(5)
        })
    );
    let _ = publisher
        .judge(read(&base, 5, rows(Toggle::On)))
        .publish(130);
    assert_eq!(publisher.record().last_refusal(), None, "confirmed");

    let _ = publisher
        .judge(read(&base, 4, rows(Toggle::On)))
        .publish(140);
    assert!(publisher.record().last_refusal().is_some());
    let _ = publisher
        .judge(read(&base, 6, rows(Toggle::Off)))
        .publish(150);
    assert_eq!(publisher.record().last_refusal(), None, "applied");
}

#[test]
fn a_refusal_before_the_first_publication_is_recorded() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let mut publisher = Publisher::new(&base.validation_scope(), 10);
    let row = || flag_row(&h.fast_path, Toggle::On, 1);
    let corrupt = read(&base, 1, [row(), row()]);
    let refusal = Refusal::Rejected(SnapshotRejection::DuplicateKey { row: 1 });
    assert_eq!(
        publisher.judge(corrupt).publish(20),
        Disposition::Refused(refusal)
    );
    let record = publisher.record();
    assert!(matches!(record, Record::Unpublished(_)));
    assert_eq!(record.last_refusal(), Some(refusal));
    assert_eq!(*record.age_origin(), 10, "registration is still the origin");

    assert_eq!(
        publisher
            .judge(read(&base, 2, [flag_row(&h.fast_path, Toggle::On, 2)]))
            .publish(30),
        Disposition::Applied
    );
    assert_eq!(publisher.record().last_refusal(), None);
}

#[test]
fn a_file_offered_as_a_read_is_refused_even_before_anything_is_published() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let scope = base.validation_scope();
    let mut publisher = Publisher::new(&scope, 10);
    let file = Candidate::from_last_good_file(&scope, version(100)).row(flag_row(
        &h.fast_path,
        Toggle::On,
        99,
    ));
    assert_eq!(
        publisher.judge(file).publish(20),
        Disposition::Refused(Refusal::FileAfterPublication)
    );
    assert!(matches!(publisher.record(), Record::Unpublished(_)));
}

#[test]
fn a_second_file_after_a_restore_is_refused_and_changes_nothing() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let scope = base.validation_scope();
    let (mut publisher, restored) = Publisher::restore(
        &scope,
        10,
        version(100),
        [flag_row(&h.fast_path, Toggle::On, 99)],
    );
    assert_eq!(restored, Restored::Published);
    let before = published(&publisher).clone();
    let second = Candidate::from_last_good_file(&scope, version(200)).row(flag_row(
        &h.fast_path,
        Toggle::Off,
        199,
    ));
    assert_eq!(
        publisher.judge(second).publish(20),
        Disposition::Refused(Refusal::FileAfterPublication)
    );
    let after = published(&publisher);
    assert!(Arc::ptr_eq(after.snapshot(), before.snapshot()));
    assert_eq!(
        after.standing(),
        Standing::Persisted {
            version: version(100)
        }
    );
    assert_eq!(*after.age_origin(), 10);
    assert_eq!(after.last_refusal(), Some(Refusal::FileAfterPublication));
}

#[test]
fn a_judged_read_that_is_not_published_changes_nothing() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let mut publisher = Publisher::new(&base.validation_scope(), 10);
    drop(publisher.judge(read(&base, 2, [flag_row(&h.fast_path, Toggle::On, 2)])));
    assert!(matches!(publisher.record(), Record::Unpublished(_)));

    let mut publisher = serving(&base, [flag_row(&h.fast_path, Toggle::On, 4)]);
    drop(publisher.judge(read(&base, 4, [])));
    drop(publisher.judge(read(&base, 6, [flag_row(&h.fast_path, Toggle::Off, 6)])));
    let record = published(&publisher);
    assert_eq!(record.snapshot().version(), version(5));
    assert_eq!((*record.age_origin(), record.last_refusal()), (100, None));
}

#[test]
fn the_publisher_carries_held_switch_states_into_every_read() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let scope = base.validation_scope();
    let mut publisher = serving(
        &base,
        [switch_row(&h.checkout_halt, SwitchState::Engaged, 3)],
    );
    let released = snapshot(
        &base,
        4,
        [switch_row(&h.checkout_halt, SwitchState::Released, 4)],
    );
    let held = read(
        &base,
        6,
        [undecodable_row("checkout_halt", "switch", "switch", 6)],
    )
    .carrying(&released)
    .unwrap();
    assert_eq!(publisher.judge(held).publish(130), Disposition::Applied);
    let view = base
        .record_view(publisher.record(), PrePublication::Unready, recent(140))
        .unwrap();
    let switch = view.switch(&h.checkout_halt);
    assert_eq!(
        switch.value(),
        SwitchState::Engaged,
        "holding never releases"
    );
    assert_eq!(switch.layer(), &Layer::Held { since: version(5) });

    let again = read(
        &base,
        7,
        [undecodable_row("checkout_halt", "switch", "switch", 7)],
    );
    assert_eq!(publisher.judge(again).publish(150), Disposition::Applied);
    let view = base
        .record_view(publisher.record(), PrePublication::Unready, recent(160))
        .unwrap();
    assert_eq!(
        view.switch(&h.checkout_halt).layer(),
        &Layer::Held { since: version(5) }
    );

    let engaged = snapshot(
        &base,
        3,
        [switch_row(&h.checkout_halt, SwitchState::Engaged, 3)],
    );
    let mut fresh = Publisher::new(&scope, 0);
    let first = read(
        &base,
        6,
        [undecodable_row("checkout_halt", "switch", "switch", 6)],
    )
    .carrying(&engaged)
    .unwrap();
    assert_eq!(fresh.judge(first).publish(10), Disposition::Applied);
    let view = base
        .record_view(fresh.record(), PrePublication::Unready, recent(20))
        .unwrap();
    assert_eq!(
        view.switch(&h.checkout_halt).value(),
        SwitchState::Released,
        "nothing was published before, so the safe state serves"
    );
}

#[test]
fn a_view_judges_the_evidence_of_the_record_it_was_built_from() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let early = serving(&base, [flag_row(&h.fast_path, Toggle::On, 4)]);
    let mut late = Publisher::new(&base.validation_scope(), 0);
    let _ = late
        .judge(read(&base, 6, [flag_row(&h.fast_path, Toggle::Off, 5)]))
        .publish(200);

    let was_at_100 = |origin: &u64| *origin == 100;
    let first = base
        .record_view(early.record(), PrePublication::Unready, was_at_100)
        .unwrap();
    let second = base
        .record_view(late.record(), PrePublication::Unready, was_at_100)
        .unwrap();
    assert_eq!(first.freshness(), Freshness::Fresh);
    assert_eq!(second.freshness(), Freshness::Stale);
    assert_eq!(first.evaluate(&h.fast_path).value(), Toggle::On);
    assert_eq!(second.evaluate(&h.fast_path).value(), Toggle::Off);
}

#[test]
fn a_record_or_candidate_of_another_base_is_refused() {
    let (catalog, h) = world();
    let base = base(catalog, &h.serving, &[]);
    let mut publisher = serving(&base, []);
    let (other_catalog, other) = world();
    let other_base = self::base(other_catalog, &other.serving, &[]);
    assert_eq!(
        other_base
            .record_view(publisher.record(), PrePublication::Unready, recent(100))
            .unwrap_err(),
        ViewError::ForeignSnapshot
    );
    assert_eq!(
        publisher.judge(read(&other_base, 6, [])).publish(110),
        Disposition::Refused(Refusal::Rejected(SnapshotRejection::ForeignScope))
    );
    assert_eq!(published(&publisher).snapshot().version(), version(5));
}
