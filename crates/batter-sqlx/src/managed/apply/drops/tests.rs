use super::{LockSet, coalesce, first_uncovered};
use crate::verification::QualifiedName;
use std::collections::{BTreeMap, HashMap};

fn locks() -> LockSet {
    LockSet(HashMap::from([
        ("s.parted".to_owned(), true),
        ("s.parted_east".to_owned(), true),
        ("s.records".to_owned(), false),
    ]))
}

fn trees() -> Vec<Vec<String>> {
    vec![
        vec!["s.parted".to_owned(), "s.parted_east".to_owned()],
        vec!["s.records".to_owned()],
        vec!["s.unlocked".to_owned()],
        Vec::new(),
    ]
}

#[test]
fn coverage_follows_each_entry_mode_over_shared_tables() {
    let (locks, trees) = (locks(), trees());
    assert_eq!(
        first_uncovered(&locks, &trees, &[("create on records", 1, false)]),
        None
    );
    assert_eq!(
        first_uncovered(
            &locks,
            &trees,
            &[
                ("create on records", 1, false),
                ("drop on records", 1, true)
            ]
        ),
        Some("drop on records")
    );
    assert_eq!(
        first_uncovered(&locks, &trees, &[("drop on parted", 0, true)]),
        None
    );
}

#[test]
fn coverage_reports_the_first_uncovered_entry() {
    let (locks, trees) = (locks(), trees());
    assert_eq!(
        first_uncovered(
            &locks,
            &trees,
            &[
                ("covered", 0, true),
                ("outside the set", 2, false),
                ("stronger lock", 1, true),
            ]
        ),
        Some("outside the set")
    );
}

#[test]
fn coverage_needs_every_member_of_a_partition_tree() {
    let locks = locks();
    let trees = vec![vec![
        "s.parted".to_owned(),
        "s.parted_east".to_owned(),
        "s.parted_west".to_owned(),
    ]];
    assert_eq!(
        first_uncovered(&locks, &trees, &[("create on parted", 0, false)]),
        Some("create on parted")
    );
}

#[test]
fn entries_without_lockable_members_are_covered() {
    let (locks, trees) = (locks(), trees());
    assert_eq!(
        first_uncovered(&locks, &trees, &[("trigger on a view", 3, true)]),
        None
    );
}

#[test]
fn lock_requests_coalesce_by_table_keeping_the_strongest_mode() {
    let parted = QualifiedName::new("s", "parted").unwrap();
    let records = QualifiedName::new("s", "records").unwrap();
    let elsewhere = QualifiedName::new("t", "records").unwrap();
    let requests = coalesce([
        (&parted, false),
        (&records, false),
        (&parted, true),
        (&parted, false),
        (&elsewhere, true),
    ]);
    assert_eq!(
        requests,
        BTreeMap::from([
            (("s", "parted"), true),
            (("s", "records"), false),
            (("t", "records"), true),
        ])
    );
}
