//! Fleet state and write eligibility on PostgreSQL 18.
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "independent contract assertions"
)]
#[path = "support/fixture.rs"]
mod fixture;
#[path = "support/presence.rs"]
mod support;
use batter_flags_core::Version;
use batter_flags_postgres::*;
use fixture::*;
use std::num::NonZeroUsize;
use support::*;

async fn beat(process: &mut ProcessPresence, snapshot: SnapshotReport) {
    process
        .heartbeat(&report(snapshot), deadline())
        .await
        .unwrap();
}

async fn published(process: &mut ProcessPresence, publication: Publication) {
    process
        .heartbeat_observed(
            HeartbeatSnapshot::Published(publication),
            &KeySample::default(),
            &KeySample::default(),
            deadline(),
        )
        .await
        .unwrap();
}

fn archive(name: &str) -> Archive {
    Archive::new(key(name), change(None))
}

fn builds(blocking: &[BlockingBuild]) -> Vec<(&str, Presence)> {
    blocking
        .iter()
        .map(|b| (b.build.as_str(), b.presence))
        .collect()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn only_a_live_control_plane_report_above_the_head_moves_the_next_version() {
    let f = Fixture::migrated().await;
    let ahead = || SnapshotReport::ControlPlane(Version::new(50));
    let mut silent = process(&f.store, Build::Base, "silent", 1, 600);
    let mut stopped = process(&f.store, Build::Base, "stopped", 60, 600);
    beat(&mut silent, ahead()).await;
    beat(&mut stopped, ahead()).await;
    stopped.stop(deadline()).await.unwrap();
    let mut file = process(&f.store, Build::Base, "file", 60, 600);
    let mut base = process(&f.store, Build::Base, "base", 60, 600);
    beat(&mut file, SnapshotReport::PersistedFile(Version::new(50))).await;
    beat(&mut base, SnapshotReport::NotLoaded).await;
    until_silent().await;

    let written = f
        .store
        .write(set("fast_path", "on", None), deadline())
        .await
        .unwrap();
    assert!(
        matches!(
            written,
            WriteOutcome::Written {
                live_declaring: 2,
                ..
            }
        ),
        "{written:?}"
    );

    let mut live = process(&f.store, Build::Base, "live", 60, 600);
    beat(&mut live, ahead()).await;
    assert!(
        matches!(
            f.store
                .write(set("fast_path", "off", None), deadline())
                .await
                .unwrap(),
            WriteOutcome::Written { write_id, .. } if write_id.version() == Version::new(51)
        ),
        "a Live process above the head moves the next version above itself"
    );
    beat(&mut live, SnapshotReport::ControlPlane(Version::new(51))).await;
    assert!(matches!(
        f.store.write(set("fast_path", "on", None), deadline()).await.unwrap(),
        WriteOutcome::Written { write_id, .. } if write_id.version() == Version::new(52)
    ));
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_report_at_or_beyond_the_jump_window_never_moves_or_refuses_a_write() {
    const WINDOW: u64 = MAX_VERSION_JUMP as u64;
    let f = Fixture::migrated().await;
    let mut wild = process(&f.store, Build::Base, "wild", 60, 600);
    let written = async |variant: &str| match f
        .store
        .write(set("fast_path", variant, None), deadline())
        .await
        .unwrap()
    {
        WriteOutcome::Written { write_id, .. } => write_id.version().get(),
        other => panic!("{other:?}"),
    };
    beat(
        &mut wild,
        SnapshotReport::ControlPlane(Version::new(i64::MAX as u64)),
    )
    .await;
    assert_eq!(written("on").await, 1);
    beat(
        &mut wild,
        SnapshotReport::ControlPlane(Version::new(1 + WINDOW)),
    )
    .await;
    assert_eq!(written("off").await, 2);
    beat(
        &mut wild,
        SnapshotReport::ControlPlane(Version::new(2 + WINDOW - 1)),
    )
    .await;
    assert_eq!(written("on").await, 2 + WINDOW);
    assert_eq!(f.head().await, (2 + WINDOW) as i64);
    let mut genuine = process(&f.store, Build::Base, "genuine", 60, 600);
    beat(
        &mut wild,
        SnapshotReport::ControlPlane(Version::new(i64::MAX as u64)),
    )
    .await;
    beat(
        &mut genuine,
        SnapshotReport::ControlPlane(Version::new(2 + WINDOW + 50)),
    )
    .await;
    assert_eq!(written("off").await, 2 + WINDOW + 51);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn decoding_and_the_archive_gate_count_live_and_silent_declarers_only() {
    let f = Fixture::migrated().await;
    let mut live = process(&f.store, Build::Base, "live", 60, 600);
    let mut silent = process(&f.store, Build::Base, "silent", 1, 600);
    let mut stopped = process(&f.store, Build::Base, "stopped", 60, 600);
    for process in [&mut live, &mut silent, &mut stopped] {
        beat(process, SnapshotReport::NotLoaded).await;
    }
    stopped.stop(deadline()).await.unwrap();
    until_silent().await;

    let written = f
        .store
        .write(set("fast_path", "on", None), deadline())
        .await
        .unwrap();
    assert!(
        matches!(
            written,
            WriteOutcome::Written {
                live_declaring: 1,
                ..
            }
        ),
        "{written:?}"
    );
    sqlx::query("UPDATE flags.flag_catalog_entries SET kind = 'mode' WHERE key = 'fast_path'")
        .execute(&f.pool)
        .await
        .unwrap();
    let WriteOutcome::Refused(Refusal::UndecodableByLiveDeclaration { builds: blocking }) = f
        .store
        .write(set("fast_path", "off", None), deadline())
        .await
        .unwrap()
    else {
        panic!("an undecodable write is refused");
    };
    assert_eq!(
        builds(&blocking),
        [("live", Presence::Live), ("silent", Presence::Silent)]
    );
    sqlx::query("UPDATE flags.flag_catalog_entries SET kind = 'release' WHERE key = 'fast_path'")
        .execute(&f.pool)
        .await
        .unwrap();

    let WriteOutcome::Refused(Refusal::StillDeclared { builds: blocking }) = f
        .store
        .archive(archive("fast_path"), deadline())
        .await
        .unwrap()
    else {
        panic!("a declared key is not archived");
    };
    assert_eq!(
        builds(&blocking),
        [("live", Presence::Live), ("silent", Presence::Silent)]
    );

    live.stop(deadline()).await.unwrap();
    silent.stop(deadline()).await.unwrap();
    assert!(matches!(
        f.store
            .write(set("fast_path", "off", None), deadline())
            .await
            .unwrap(),
        WriteOutcome::WrittenUndeclared {
            basis: UndeclaredBasis::NoLiveDeclarer,
            ..
        }
    ));
    assert!(matches!(
        f.store
            .archive(archive("fast_path"), deadline())
            .await
            .unwrap(),
        WriteOutcome::WrittenUndeclared { .. }
    ));
    sqlx::query("DELETE FROM flags.flag_processes")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(matches!(
        f.store
            .write(
                Write::kill(
                    key("halt"),
                    batter_flags_core::SwitchState::Engaged,
                    change(None)
                ),
                deadline()
            )
            .await
            .unwrap(),
        WriteOutcome::WrittenUndeclared {
            basis: UndeclaredBasis::Orphaned,
            ..
        }
    ));
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_rollout_counts_only_live_control_plane_publications() {
    let f = Fixture::migrated().await;
    let v = Version::new;
    let seeded = f
        .store
        .write(
            Write::explicit(
                key("seed"),
                ExplicitValue::ModeToggle(batter_flags_core::Toggle::On),
                change(None),
            ),
            deadline(),
        )
        .await
        .unwrap();
    let WriteOutcome::WrittenUndeclared { write_id: seed, .. } = seeded else {
        panic!("expected committed seed")
    };
    assert_eq!(
        f.store.rollout(seed, deadline()).await.unwrap().1,
        Rollout::NoLiveProcess
    );

    f.close().await;
    let f = Fixture::migrated().await;
    let mut early = process(&f.store, Build::Base, "a-early", 60, 600);
    let mut late = process(&f.store, Build::Extended, "b-late", 60, 600);
    let mut file = process(&f.store, Build::Base, "c-file", 60, 600);
    let mut silent = process(&f.store, Build::Base, "d-silent", 1, 600);
    let mut stopped = process(&f.store, Build::Base, "e-stopped", 60, 600);
    for process in [&mut early, &mut late, &mut file, &mut silent, &mut stopped] {
        beat(process, SnapshotReport::NotLoaded).await;
    }
    stopped.stop(deadline()).await.unwrap();
    let mut publications = Vec::new();
    let mut writes = Vec::new();
    for variant in ["on", "off", "on", "off", "on"] {
        let written = f
            .store
            .write(set("fast_path", variant, None), deadline())
            .await
            .unwrap();
        let WriteOutcome::Written { write_id, .. } = written else {
            panic!("{written:?}")
        };
        writes.push(write_id);
        publications.push(f.store.load(deadline()).await.unwrap().publication());
    }
    published(&mut early, publications[2]).await;
    published(&mut late, publications[4]).await;
    beat(&mut file, SnapshotReport::PersistedFile(v(5))).await;
    until_silent().await;

    let fleet = f.store.fleet(deadline()).await.unwrap();
    assert_eq!(fleet.head(), v(5));
    assert_eq!(fleet.processes().len(), 5);
    assert_eq!(
        f.store.rollout(writes[2], deadline()).await.unwrap().1,
        Rollout::Pending {
            reached: 2,
            behind: vec![file.process()]
        },
        "a persisted file never counts as applied"
    );
    assert_eq!(
        f.store.rollout(writes[3], deadline()).await.unwrap().1,
        Rollout::Pending {
            reached: 1,
            behind: vec![early.process(), file.process()]
        }
    );
    published(&mut early, publications[4]).await;
    published(&mut file, publications[4]).await;
    assert_eq!(
        f.store.rollout(writes[4], deadline()).await.unwrap().1,
        Rollout::Reached {
            live: NonZeroUsize::new(3).unwrap()
        }
    );

    let declaring = f
        .store
        .fleet_declaring(&key("checkout"), deadline())
        .await
        .unwrap();
    let names: Vec<_> = declaring
        .processes()
        .iter()
        .map(FleetProcess::build)
        .collect();
    assert_eq!(names, ["b-late"]);
    let states: Vec<_> = fleet.processes().iter().map(FleetProcess::state).collect();
    assert_eq!(
        states,
        [
            ProcessState::Live,
            ProcessState::Live,
            ProcessState::Live,
            ProcessState::Silent,
            ProcessState::Stopped
        ]
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn identical_rows_at_a_reused_version_can_confirm_the_new_history_without_another_write() {
    use batter_flags_core::{
        Toggle,
        low_level::{Disposition, Publisher},
    };

    async fn publish_first(f: &Fixture) -> WriteId {
        let request = Write::explicit(
            key("fast_path"),
            ExplicitValue::ReleaseToggle(Toggle::On),
            change(None),
        );
        let written = f.store.write(request, deadline()).await.unwrap();
        let WriteOutcome::WrittenUndeclared { write_id, .. } = written else {
            panic!("{written:?}");
        };
        write_id
    }

    let original = Fixture::migrated().await;
    let old_id = publish_first(&original).await;
    let old = original.store.load(deadline()).await.unwrap();
    let old_publication = old.publication();
    let scope = base_for(Build::Base).validation_scope();
    let mut reader = Publisher::new(&scope, 0);
    assert_eq!(
        reader.judge(old.candidate(&scope)).publish(1),
        Disposition::Applied
    );
    original.close().await;

    let restored = Fixture::migrated().await;
    let new_id = publish_first(&restored).await;
    assert_eq!(old_id.version(), new_id.version());
    assert_ne!(old_id, new_id);
    let mut running = process(&restored.store, Build::Base, "running", 60, 600);
    published(&mut running, old_publication).await;
    assert_eq!(
        restored.store.rollout(new_id, deadline()).await.unwrap().1,
        Rollout::Pending {
            reached: 0,
            behind: vec![running.process()]
        },
    );
    let new = restored.store.load(deadline()).await.unwrap();
    let current = new.publication();
    assert_eq!(
        reader.judge(new.candidate(&scope)).publish(2),
        Disposition::Confirmed
    );
    published(&mut running, current).await;
    assert_eq!(
        restored.store.rollout(new_id, deadline()).await.unwrap().1,
        Rollout::Reached {
            live: NonZeroUsize::new(1).unwrap()
        },
    );
    assert_eq!(
        restored.store.fleet(deadline()).await.unwrap().head(),
        new_id.version()
    );
    restored.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_report_above_the_head_never_counts_as_reached() {
    let f = Fixture::migrated().await;
    let mut wild = process(&f.store, Build::Base, "a-wild", 60, 600);
    let mut applied = process(&f.store, Build::Base, "b-applied", 60, 600);
    beat(
        &mut wild,
        SnapshotReport::ControlPlane(Version::new(i64::MAX as u64)),
    )
    .await;
    let WriteOutcome::Written { write_id, .. } = f
        .store
        .write(set("fast_path", "on", None), deadline())
        .await
        .unwrap()
    else {
        panic!("the write lands");
    };
    let version = write_id.version();
    assert_eq!(version, Version::new(1), "a wild report moves no write");
    published(
        &mut applied,
        f.store.load(deadline()).await.unwrap().publication(),
    )
    .await;
    let fleet = f.store.fleet(deadline()).await.unwrap();
    assert_eq!(fleet.head(), version);
    assert_eq!(
        f.store.rollout(write_id, deadline()).await.unwrap().1,
        Rollout::Pending {
            reached: 1,
            behind: vec![wild.process()]
        }
    );
    // A restored store can reuse a version before the next refresh detects digest drift.
    let previous = Fixture::migrated().await;
    let written = previous
        .store
        .write(
            Write::explicit(
                key("other"),
                ExplicitValue::Switch(batter_flags_core::SwitchState::Engaged),
                change(None),
            ),
            deadline(),
        )
        .await
        .unwrap();
    assert!(
        matches!(written, WriteOutcome::WrittenUndeclared { .. }),
        "{written:?}"
    );
    let WriteOutcome::WrittenUndeclared {
        write_id: reused, ..
    } = written
    else {
        panic!("{written:?}")
    };
    assert_eq!(
        f.store.rollout(reused, deadline()).await.unwrap().1,
        Rollout::WriteAbsent
    );
    let other = previous.store.load(deadline()).await.unwrap().publication();
    assert_eq!(other.version(), version);
    published(&mut wild, other).await;
    let fleet = f.store.fleet(deadline()).await.unwrap();
    assert_eq!(fleet.head(), version);
    assert_eq!(
        f.store.rollout(write_id, deadline()).await.unwrap().1,
        Rollout::Pending {
            reached: 1,
            behind: vec![wild.process()]
        }
    );
    previous.close().await;
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_new_row_takes_the_running_declarers_shape_over_a_stopped_builds() {
    let f = Fixture::migrated().await;
    let mut running = process(&f.store, Build::Base, "running", 60, 600);
    let mut rolled_back = process(&f.store, Build::Extended, "rolled-back", 60, 600);
    beat(&mut running, SnapshotReport::NotLoaded).await;
    beat(&mut rolled_back, SnapshotReport::NotLoaded).await;
    rolled_back.stop(deadline()).await.unwrap();
    for statement in [
        "UPDATE flags.flag_catalog_entries SET kind = 'mode', value_type = 'enum' \
         WHERE key = 'fast_path' AND manifest_digest = \
         (SELECT manifest_digest FROM flags.flag_processes WHERE build = 'rolled-back')",
        "UPDATE flags.flag_catalogs SET last_referenced_at = \
         CASE WHEN manifest_digest = (SELECT manifest_digest FROM flags.flag_processes \
         WHERE build = 'rolled-back') THEN clock_timestamp() ELSE clock_timestamp() - interval '1 hour' END",
    ] {
        sqlx::query(statement).execute(&f.pool).await.unwrap();
    }
    let written = f
        .store
        .write(set("fast_path", "on", None), deadline())
        .await
        .unwrap();
    assert!(
        matches!(
            written,
            WriteOutcome::Written {
                live_declaring: 1,
                ..
            }
        ),
        "{written:?}"
    );
    let (kind, value_type): (String, String) =
        sqlx::query_as("SELECT kind, value_type FROM flags.flag_state WHERE name = 'fast_path'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!((kind.as_str(), value_type.as_str()), ("release", "toggle"));
    f.close().await;
}
