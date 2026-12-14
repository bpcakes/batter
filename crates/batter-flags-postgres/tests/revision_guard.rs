//! Conditional writes across histories with reused counter values.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]

#[path = "support/fixture.rs"]
mod fixture;

use batter_flags_postgres::{Refusal, RevisionGuard, WriteOutcome};
use fixture::{Fixture, deadline, set};

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_reused_counter_cannot_authorize_a_change_in_another_history() {
    let first = Fixture::migrated().await;
    let restored = Fixture::migrated().await;
    for (f, value) in [(&first, "off"), (&restored, "on")] {
        f.seed("mode", "mode", "enum", "orphan").await;
        let write = f
            .store
            .write(set("mode", value, Some(RevisionGuard::Initial)), deadline())
            .await
            .unwrap();
        let WriteOutcome::WrittenUndeclared { write_id, .. } = write else {
            panic!("expected first write: {write:?}");
        };
        assert_eq!(f.revision("mode").await, RevisionGuard::At(write_id));
    }
    let original = first.revision("mode").await;
    let current = restored.revision("mode").await;
    assert_eq!(original.version(), current.version());
    assert_ne!(original, current);

    let write = |state, guard| {
        restored
            .store
            .write(set("mode", state, Some(guard)), deadline())
    };
    assert!(matches!(
        write("express", original).await.unwrap(),
        WriteOutcome::Refused(Refusal::RevisionHistoryMismatch)
    ));
    assert!(matches!(
        write("on", original).await.unwrap(),
        WriteOutcome::Unchanged { .. }
    ));
    assert_eq!(restored.head().await, 1);
    assert_eq!(restored.revision("mode").await, current);
    assert!(matches!(
        write("express", current).await.unwrap(),
        WriteOutcome::WrittenUndeclared { .. }
    ));
    restored.close().await;
    first.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_later_watermark_in_the_same_history_can_guard_an_unchanged_key() {
    let f = Fixture::migrated().await;
    for key in ["mode", "other"] {
        f.seed(key, "mode", "enum", "orphan").await;
        assert!(matches!(
            f.store
                .write(set(key, "on", None), deadline())
                .await
                .unwrap(),
            WriteOutcome::WrittenUndeclared { .. }
        ));
    }
    let watermark = f.revision("other").await;
    assert!(matches!(
        f.store
            .write(set("mode", "off", Some(watermark)), deadline())
            .await
            .unwrap(),
        WriteOutcome::WrittenUndeclared { .. }
    ));
    f.close().await;
}
