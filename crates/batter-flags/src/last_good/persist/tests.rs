#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "failure-contract assertions"
)]

use super::*;
use std::time::Duration;

mod concurrent;

struct Directory(std::path::PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("batter-persist-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Arc<SnapshotDirectory> {
        Arc::new(SnapshotDirectory::open(self.path()).unwrap())
    }

    fn path(&self) -> SnapshotFilePath {
        SnapshotFilePath::new(&self.0, "snapshot.bfsn").unwrap()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn snapshot(version: u64) -> FileSnapshot {
    FileSnapshot {
        scope: "FLAG_:serving".into(),
        catalog_digest: [0; 32],
        manifest_digest: [0; 32],
        version,
        entries: Vec::new(),
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn write_selected(selected: Selected, path: &SnapshotFilePath) {
    let bytes = format::encode(&selected.file).unwrap();
    let outcome = write(path, &bytes, &selected.written, selected.file.version);
    assert_eq!(selected.finish(outcome), Ok(Persisted::Written));
}

#[tokio::test]
async fn abandoned_write_keeps_admission_until_completion_and_next_selection_sees_its_history() {
    let directory = Directory::new();
    let path = directory.path();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    let selected = persister.select().unwrap().unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let (done, completed) = tokio::sync::oneshot::channel();
    let task = tokio::task::spawn_blocking(move || {
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        write_selected(selected, &path);
        std::fs::write(path.file(), format::encode(&snapshot(99)).unwrap()).unwrap();
        done.send(()).unwrap();
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(10), task)
            .await
            .is_err()
    );
    persister.offer(snapshot(2));
    assert_eq!(
        persister.attempt(deadline()).await,
        Err(PersistFailure::Busy)
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), completed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persister.attempt(deadline()).await,
        Ok(Persisted::Preserved)
    );
    assert_eq!(
        format::decode(&std::fs::read(directory.path().file()).unwrap())
            .unwrap()
            .version,
        99
    );
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Idle));
}

#[tokio::test]
async fn dropped_selection_retains_the_latest_offer_for_retry() {
    let directory = Directory::new();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    let selected = persister.select().unwrap().unwrap();
    persister.offer(snapshot(2));
    drop(selected);
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(
        format::decode(&std::fs::read(directory.path().file()).unwrap())
            .unwrap()
            .version,
        2
    );
}

#[tokio::test]
async fn failed_selection_is_retryable_and_the_first_write_may_replace_pre_restore_state() {
    let directory = Directory::new();
    let path = directory.path();
    std::fs::write(path.file(), format::encode(&snapshot(99)).unwrap()).unwrap();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    let selected = persister.select().unwrap().unwrap();
    assert_eq!(
        selected.finish(Err(PersistFailure::Io)),
        Err(PersistFailure::Io)
    );
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(
        format::decode(&std::fs::read(directory.path().file()).unwrap())
            .unwrap()
            .version,
        1
    );
}

fn on_disk(directory: &Directory) -> u64 {
    format::decode(&std::fs::read(directory.path().file()).unwrap())
        .unwrap()
        .version
}

fn lock_pause(persister: &Persister) -> MutexGuard<'_, Option<Pause>> {
    persister
        .pause
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

async fn settled(persister: &Persister) {
    let until = Instant::now() + Duration::from_secs(5);
    while !matches!(lock(&persister.state).phase, Phase::Ready) {
        assert!(Instant::now() < until, "the abandoned write did not finish");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn an_unconfirmed_replacement_spends_the_first_write_so_its_retry_keeps_a_newer_file() {
    let directory = Directory::new();
    let path = directory.path();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    let selected = persister.select().unwrap().unwrap();
    let bytes = format::encode(&selected.file).unwrap();
    assert_eq!(
        write(&path, &bytes, &selected.written, 1),
        Ok(Persisted::Written)
    );
    assert_eq!(
        selected.finish(Err(PersistFailure::NotDurable)),
        Err(PersistFailure::NotDurable)
    );
    std::fs::write(path.file(), format::encode(&snapshot(99)).unwrap()).unwrap();
    assert_eq!(
        persister.attempt(deadline()).await,
        Ok(Persisted::Preserved)
    );
    assert_eq!(on_disk(&directory), 99);
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Idle));
}

#[tokio::test]
async fn an_unconfirmed_replacement_stays_queued_and_is_retried_over_its_own_file() {
    let directory = Directory::new();
    let path = directory.path();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    let selected = persister.select().unwrap().unwrap();
    let bytes = format::encode(&selected.file).unwrap();
    assert_eq!(
        write(&path, &bytes, &selected.written, 1),
        Ok(Persisted::Written)
    );
    assert_eq!(
        selected.finish(Err(PersistFailure::NotDurable)),
        Err(PersistFailure::NotDurable)
    );
    persister.offer(snapshot(1));
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(on_disk(&directory), 1);
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Idle));
}

#[tokio::test]
async fn a_write_the_deadline_abandons_through_attempt_holds_admission_and_records_its_outcome() {
    let directory = Directory::new();
    let path = directory.path();
    let (persister, release) = Persister::held(directory.open());
    persister.offer(snapshot(1));
    assert_eq!(
        persister
            .attempt(Instant::now() + Duration::from_millis(20))
            .await,
        Err(PersistFailure::Deadline)
    );
    persister.offer(snapshot(2));
    assert_eq!(
        persister.attempt(deadline()).await,
        Err(PersistFailure::Busy)
    );
    release.send(()).unwrap();
    settled(&persister).await;
    assert_eq!(on_disk(&directory), 1);
    std::fs::write(path.file(), format::encode(&snapshot(99)).unwrap()).unwrap();
    assert_eq!(
        persister.attempt(deadline()).await,
        Ok(Persisted::Preserved)
    );
    assert_eq!(on_disk(&directory), 99);
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Idle));
}

#[tokio::test]
async fn an_attempt_during_an_in_flight_write_is_refused_before_it_can_hold_stale_history() {
    let directory = Directory::new();
    let path = directory.path();
    let (persister, release_first) = Persister::held(directory.open());
    persister.offer(snapshot(1));
    assert_eq!(
        persister
            .attempt(Instant::now() + Duration::from_millis(20))
            .await,
        Err(PersistFailure::Deadline)
    );
    persister.offer(snapshot(2));
    let (reached, resume) = persister.pause_before_submission();
    let second = persister.attempt(deadline());
    tokio::pin!(second);
    // A pause here would expose a second selection using stale overwrite permission.
    let early = tokio::select! {
        outcome = &mut second => Some(outcome),
        _ = reached => None,
    };
    release_first.send(()).unwrap();
    settled(&persister).await;
    std::fs::write(path.file(), format::encode(&snapshot(99)).unwrap()).unwrap();
    let outcome = match early {
        Some(outcome) => {
            // The refused attempt never reached the pause. Disarm it before the next write.
            drop(resume);
            drop(lock_pause(&persister).take());
            outcome
        }
        None => {
            resume.send(()).unwrap();
            bounded(second).await
        }
    };
    assert_eq!(outcome, Err(PersistFailure::Busy));
    assert_eq!(on_disk(&directory), 99);
    assert_eq!(
        bounded(persister.attempt(deadline())).await,
        Ok(Persisted::Preserved)
    );
    assert_eq!(on_disk(&directory), 99);
}

async fn bounded<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the attempt finished within five seconds")
}

#[test]
fn a_stale_selection_cannot_release_a_newer_one() {
    let directory = Directory::new();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    let first = persister.select().unwrap().unwrap();
    let stale = Selected {
        state: first.state.clone(),
        file: first.file.clone(),
        written: first.written.clone(),
        selection: first.selection,
    };
    assert_eq!(first.finish(Ok(Persisted::Written)), Ok(Persisted::Written));
    assert_eq!(
        persister.status(),
        LastGoodStatus::UpToDate {
            written: Some(Version::new(1))
        }
    );
    persister.offer(snapshot(2));
    let second = persister.select().unwrap().unwrap();
    drop(stale);
    assert!(
        matches!(persister.select(), Err(PersistFailure::Busy)),
        "the newer selection still holds admission"
    );
    assert_eq!(
        persister.status(),
        LastGoodStatus::Writing {
            version: Version::new(2),
            written: Some(Version::new(1))
        }
    );
    drop(second);
    assert!(persister.select().unwrap().is_some());
}

#[tokio::test]
async fn a_publication_too_large_for_the_file_is_not_retried() {
    let directory = Directory::new();
    let persister = Persister::new(directory.open());
    let mut large = snapshot(4);
    large.entries.push(format::FileEntry {
        key: "huge".into(),
        kind: "mode".into(),
        value_type: "toggle".into(),
        fingerprint: [0; 32],
        updated_version: 4,
        value: format::EntryValue::State("x".repeat(format::LIMIT + 1)),
    });
    persister.offer(large.clone());
    assert_eq!(
        persister.attempt(deadline()).await,
        Err(PersistFailure::TooLarge)
    );
    let too_large = LastGoodStatus::TooLarge {
        version: Version::new(4),
        written: None,
    };
    assert_eq!(persister.status(), too_large);
    assert!(!persister.wants(4));
    assert!(persister.wants(5));
    for _ in 0..2 {
        persister.offer(large.clone());
        assert_eq!(persister.status(), too_large);
        assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Idle));
    }
    persister.offer(snapshot(5));
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
}

#[tokio::test]
async fn a_publication_dropped_for_a_newer_file_is_not_attempted_again() {
    let directory = Directory::new();
    let persister = Persister::new(directory.open());
    assert!(persister.wants(1), "an empty queue takes any version");
    persister.offer(snapshot(1));
    assert!(!persister.wants(1), "a waiting version is not copied again");
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert!(!persister.wants(1), "nor a written one");
    std::fs::write(
        directory.path().file(),
        format::encode(&snapshot(99)).unwrap(),
    )
    .unwrap();
    persister.offer(snapshot(3));
    assert_eq!(
        persister.attempt(deadline()).await,
        Ok(Persisted::Preserved)
    );
    assert!(!persister.wants(3));
    persister.offer(snapshot(3));
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Idle));
    assert_eq!(on_disk(&directory), 99);
    persister.offer(snapshot(100));
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(on_disk(&directory), 100);
}

#[tokio::test]
async fn a_failure_is_reported_while_its_publication_waits_and_cleared_by_a_write() {
    let directory = Directory::new();
    let path = directory.path();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(7));
    let lock = std::fs::File::open(path.directory()).unwrap();
    lock.lock().unwrap();
    assert_eq!(
        persister.attempt(deadline()).await,
        Err(PersistFailure::Busy)
    );
    let waiting = LastGoodStatus::Waiting {
        version: Version::new(7),
        written: None,
        last_failure: Some(PersistFailure::Busy),
    };
    assert_eq!(persister.status(), waiting);
    persister.offer(snapshot(7));
    assert_eq!(persister.status(), waiting);
    lock.unlock().unwrap();
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(
        persister.status(),
        LastGoodStatus::UpToDate {
            written: Some(Version::new(7))
        }
    );
}

#[tokio::test(start_paused = true)]
async fn expiry_before_submission_keeps_the_publication_queued() {
    let directory = Directory::new();
    let path = directory.path();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(4));
    assert_eq!(
        persister.attempt(Instant::now()).await,
        Err(PersistFailure::Deadline)
    );
    let (selected, resume) = persister.pause_before_submission();
    let by = Instant::now() + Duration::from_secs(1);
    let attempt = persister.attempt(by);
    tokio::pin!(attempt);
    tokio::select! {
        () = async { selected.await.unwrap(); } => {}
        _ = &mut attempt => panic!("write completed before release"),
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    resume.send(()).unwrap();
    assert_eq!(attempt.await, Err(PersistFailure::Deadline));
    assert!(!path.file().exists());
    assert_eq!(
        persister.status(),
        LastGoodStatus::Waiting {
            version: Version::new(4),
            written: None,
            last_failure: Some(PersistFailure::Deadline)
        }
    );
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(on_disk(&directory), 4);
}

#[tokio::test]
async fn inability_to_compare_the_existing_file_keeps_the_retry_and_destination() {
    let directory = Directory::new();
    let path = directory.path();
    let persister = Persister::new(directory.open());
    persister.offer(snapshot(1));
    assert_eq!(persister.attempt(deadline()).await, Ok(Persisted::Written));

    // ELOOP fails the read even if the test account has elevated permissions.
    std::fs::remove_file(path.file()).unwrap();
    std::os::unix::fs::symlink(path.file(), path.file()).unwrap();
    persister.offer(snapshot(2));
    assert_eq!(persister.attempt(deadline()).await, Err(PersistFailure::Io));
    assert!(path.file().is_symlink());
    assert_eq!(
        persister.status(),
        LastGoodStatus::Waiting {
            version: Version::new(2),
            written: Some(Version::new(1)),
            last_failure: Some(PersistFailure::Io)
        }
    );
    std::fs::remove_file(path.file()).unwrap();
    std::fs::write(path.file(), format::encode(&snapshot(3)).unwrap()).unwrap();
    assert_eq!(
        persister.attempt(deadline()).await,
        Ok(Persisted::Preserved)
    );
    assert_eq!(on_disk(&directory), 3);
}
