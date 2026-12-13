//! Pruning heartbeat records on PostgreSQL 18.
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "independent contract assertions"
)]
#[path = "support/fixture.rs"]
mod fixture;
#[path = "support/presence.rs"]
mod support;
use batter_flags_postgres::*;
use fixture::*;
use std::time::Duration;
use support::*;

async fn count(f: &Fixture, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&f.pool).await.unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn each_row_is_pruned_by_its_own_expiry_and_retention() {
    let f = Fixture::migrated().await;
    let mut brief = process(&f.store, Build::Base, "brief", 1, 1);
    let mut kept = process(&f.store, Build::Base, "kept", 1, 3600);
    let mut live = process(&f.store, Build::Base, "live", 3600, 1);
    for process in [&mut brief, &mut kept, &mut live] {
        process
            .heartbeat(&report(SnapshotReport::NotLoaded), deadline())
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    let states: Vec<_> = f
        .store
        .fleet(deadline())
        .await
        .unwrap()
        .processes()
        .iter()
        .map(|p| (p.build().to_owned(), p.state()))
        .collect();
    assert_eq!(
        states,
        [
            ("brief".into(), ProcessState::Silent),
            ("kept".into(), ProcessState::Silent),
            ("live".into(), ProcessState::Live),
        ]
    );
    let limit = PruneLimit::new(100).unwrap();
    let pruned = f.store.prune(limit, deadline()).await.unwrap();
    assert_eq!(
        pruned,
        Pruned {
            processes: 1,
            catalogs: 0
        }
    );
    let left: Vec<String> =
        sqlx::query_scalar("SELECT build FROM flags.flag_processes ORDER BY build")
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(left, ["kept", "live"]);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn prune_deletes_only_catalogs_unreferenced_for_thirty_days() {
    let f = Fixture::migrated().await;
    let mut old = process(&f.store, Build::Base, "old", 60, 600);
    let mut current = process(&f.store, Build::Extended, "current", 60, 600);
    for process in [&mut old, &mut current] {
        process
            .heartbeat(&report(SnapshotReport::NotLoaded), deadline())
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM flags.flag_processes WHERE build = 'old'")
        .execute(&f.pool)
        .await
        .unwrap();
    let limit = PruneLimit::new(100).unwrap();
    sqlx::query("UPDATE flags.flag_catalogs SET last_referenced_at = clock_timestamp() - interval '29 days'")
        .execute(&f.pool).await.unwrap();
    assert_eq!(
        f.store.prune(limit, deadline()).await.unwrap(),
        Pruned::default()
    );

    sqlx::query("UPDATE flags.flag_catalogs SET last_referenced_at = clock_timestamp() - interval '31 days'")
        .execute(&f.pool).await.unwrap();
    let pruned = f.store.prune(limit, deadline()).await.unwrap();
    assert_eq!(
        pruned,
        Pruned {
            processes: 0,
            catalogs: 1
        },
        "a referenced catalog stays"
    );
    assert_eq!(
        count(&f, "SELECT count(*) FROM flags.flag_catalogs").await,
        1
    );
    assert_eq!(
        count(&f, "SELECT count(*) FROM flags.flag_catalog_entries").await,
        3
    );

    current
        .heartbeat(&report(SnapshotReport::NotLoaded), deadline())
        .await
        .unwrap();
    assert_eq!(count(&f, "SELECT count(*) FROM flags.flag_catalogs WHERE last_referenced_at > clock_timestamp() - interval '1 minute'").await, 1);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn pruning_preserves_the_last_heartbeat_across_daily_sampling_and_split_batches() {
    let f = Fixture::migrated().await;
    let mut earlier = process(&f.store, Build::Base, "earlier", 3_600, 1);
    let mut later = process(&f.store, Build::Base, "later", 1, 1);
    let snapshot = report(SnapshotReport::NotLoaded);
    earlier.heartbeat(&snapshot, deadline()).await.unwrap();
    sqlx::query("UPDATE flags.flag_catalogs SET last_referenced_at = clock_timestamp() - interval '23 hours'")
        .execute(&f.pool).await.unwrap();
    later.heartbeat(&snapshot, deadline()).await.unwrap();
    // The sample is over 30 days old. Both heartbeats are younger, and the newer one expires first.
    sqlx::query("UPDATE flags.flag_catalogs SET last_referenced_at = last_referenced_at - interval '29 days 3 hours'")
        .execute(&f.pool).await.unwrap();
    sqlx::query(
        "UPDATE flags.flag_processes SET last_seen_at = last_seen_at - interval '29 days 3 hours', \
                 expires_at = expires_at - interval '29 days 3 hours'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(count(&f, "SELECT count(*) FROM flags.flag_catalogs WHERE last_referenced_at < clock_timestamp() - interval '30 days'").await, 1);
    let latest: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT last_seen_at FROM flags.flag_processes WHERE build = 'later'")
            .fetch_one(&f.pool)
            .await
            .unwrap();

    let one = PruneLimit::new(1).unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("SELECT manifest_digest FROM flags.flag_catalogs FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    assert_eq!(
        f.store.prune(one, deadline()).await.unwrap(),
        Pruned::default()
    );
    holder.commit().await.unwrap();

    for _ in 0..2 {
        assert_eq!(
            f.store.prune(one, deadline()).await.unwrap(),
            Pruned {
                processes: 1,
                catalogs: 0
            },
        );
        let remembered: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT last_referenced_at FROM flags.flag_catalogs")
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(remembered, latest);
    }
    sqlx::query(
        "UPDATE flags.flag_catalogs SET last_referenced_at = last_referenced_at - interval '1 day'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        f.store.prune(one, deadline()).await.unwrap(),
        Pruned {
            processes: 0,
            catalogs: 1
        },
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn pruning_one_stopped_build_preserves_the_newest_declaration_for_a_first_write() {
    let f = Fixture::migrated().await;
    for (build, label) in [(Build::Mode, "earlier"), (Build::Base, "later")] {
        let mut presence = process(&f.store, build, label, 1, 1);
        presence
            .heartbeat(&report(SnapshotReport::NotLoaded), deadline())
            .await
            .unwrap();
        presence.stop(deadline()).await.unwrap();
    }
    // Both daily samples predate both final heartbeats. Only the earlier build retires first.
    sqlx::raw_sql(
        "UPDATE flags.flag_catalogs c SET last_referenced_at = statement_timestamp() -
            CASE p.build WHEN 'earlier' THEN interval '4 hours' ELSE interval '3 hours' END
         FROM flags.flag_processes p WHERE p.manifest_digest = c.manifest_digest;
         UPDATE flags.flag_processes SET last_seen_at = statement_timestamp() -
            CASE build WHEN 'earlier' THEN interval '2 hours' ELSE interval '1 hour' END;
         UPDATE flags.flag_processes SET expires_at = last_seen_at + interval '1 second'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let flag = key("fast_path");
    let one = PruneLimit::new(1).unwrap();
    let before = f.store.key(&flag, deadline()).await.unwrap();
    assert_eq!(before.kind.as_deref(), Some("release"));
    assert_eq!(f.store.prune(one, deadline()).await.unwrap().processes, 1);
    let after = f.store.key(&flag, deadline()).await.unwrap();
    assert_eq!(after.kind, before.kind);
    assert_eq!(after.value_type, before.value_type);
    assert!(matches!(
        f.store
            .write(set("fast_path", "on", None), deadline())
            .await
            .unwrap(),
        WriteOutcome::WrittenUndeclared { .. }
    ));
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM flags.flag_state WHERE name = 'fast_path'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(kind, "release");
    assert_eq!(f.store.prune(one, deadline()).await.unwrap().processes, 1);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn prune_deletes_at_most_its_limit_and_passes_locked_rows_by() {
    let f = Fixture::migrated().await;
    for n in 0..3 {
        let mut brief = process(&f.store, Build::Base, &format!("brief-{n}"), 1, 1);
        brief
            .heartbeat(&report(SnapshotReport::NotLoaded), deadline())
            .await
            .unwrap();
    }
    for n in 0..3_u8 {
        sqlx::query("INSERT INTO flags.flag_catalogs(manifest_digest, manifest, last_referenced_at) VALUES ($1, '{}', clock_timestamp() - interval '40 days')")
            .bind(vec![n; 32]).execute(&f.pool).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    let two = PruneLimit::new(2).unwrap();
    assert_eq!(
        f.store.prune(two, deadline()).await.unwrap(),
        Pruned {
            processes: 2,
            catalogs: 2
        }
    );

    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("SELECT process_id FROM flags.flag_processes FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query(
        "SELECT manifest_digest FROM flags.flag_catalogs WHERE manifest = '{}' FOR KEY SHARE",
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    let started = std::time::Instant::now();
    assert_eq!(
        f.store.prune(two, deadline()).await.unwrap(),
        Pruned::default()
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a prune never waits on a held row"
    );
    holder.commit().await.unwrap();
    assert_eq!(
        f.store.prune(two, deadline()).await.unwrap(),
        Pruned {
            processes: 1,
            catalogs: 1
        }
    );
    f.close().await;
}
