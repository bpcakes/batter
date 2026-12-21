use super::{Group, overlapping_groups};

fn parsed(group: &Group<'_>) -> Vec<bool> {
    group
        .all()
        .map(|route| route.segments.get().is_some())
        .collect()
}

#[tokio::test]
async fn first_matching_pair_stops_before_later_groups_and_guarded_routes() {
    let first = ["/other".to_owned(), "/shared/{id}".to_owned()];
    let guarded = ["/items".to_owned()];
    let second = ["/unrelated".to_owned()];
    let shared = ["/shared/new".to_owned()];
    let groups = [
        Group::new("one", &guarded, [first.as_slice()].into_iter()),
        Group::new("two", &shared, [second.as_slice()].into_iter()),
        Group::new("three", &guarded, std::iter::empty()),
    ];
    assert_eq!(
        overlapping_groups(&groups).await,
        Some(("one", "two")),
        "the first group overlaps both later groups"
    );
    assert_eq!(
        parsed(&groups[0]),
        [true, true, false],
        "declared before guarded"
    );
    assert_eq!(
        parsed(&groups[1]),
        [true, true],
        "restart the inner iterator"
    );
    assert_eq!(parsed(&groups[2]), [false], "stop after the first witness");
}

#[tokio::test]
async fn within_group_checks_guarded_before_the_next_declaration() {
    let first = ["/files/{*rest}".to_owned()];
    let second = ["/files/archive".to_owned()];
    let guard = ["/files/current".to_owned()];
    let declared = [first.as_slice(), second.as_slice()];
    let group = Group::new("one", &guard, declared.into_iter());
    assert!(group.declared_overlap().await, "guarded route overlaps");
    assert_eq!(
        parsed(&group),
        [true, false, true],
        "stop before the second declaration"
    );

    let group = Group::new("two", &[], declared.into_iter());
    assert!(group.declared_overlap().await, "declared routes overlap");
    assert_eq!(parsed(&group), [true, true], "compare both declarations");
}

#[tokio::test]
async fn a_failed_parse_is_cached_and_still_counts_as_a_conflict() {
    let invalid = ["/items/{id}.json".to_owned()];
    let other = ["/unrelated".to_owned()];
    let groups = [
        Group::new("unsupported", &invalid, std::iter::empty()),
        Group::new("other", &other, std::iter::empty()),
    ];
    assert_eq!(
        overlapping_groups(&groups).await,
        Some(("unsupported", "other")),
        "an unknown pattern cannot establish disjointness"
    );
    assert_eq!(
        groups[0].guarded[0].segments.get(),
        Some(&None),
        "cache the negative result"
    );
}
