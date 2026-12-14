use super::*;

#[test]
fn replacing_a_parent_symlink_cannot_redirect_a_locked_write() {
    use std::{fs, os::unix::fs::symlink};

    let first = Directory::new();
    let second = Directory::new();
    fs::write(first.path().file(), format::encode(&snapshot(4)).unwrap()).unwrap();
    fs::write(second.path().file(), format::encode(&snapshot(9)).unwrap()).unwrap();
    let residue = second.0.join("snapshot.bfsn.tmp");
    fs::write(&residue, b"in flight").unwrap();
    let link = first.0.join("active");
    symlink(&first.0, &link).unwrap();
    let path = SnapshotFilePath::new(&link, "snapshot.bfsn").unwrap();
    let (writer, current) = LockedDirectory::acquire(&path).unwrap();
    let Initial::Read { bytes, .. } = current else {
        panic!("missing current publication");
    };
    assert_eq!(format::decode(&bytes).unwrap().version, 4);
    let replacement = first.0.join("next");
    symlink(&second.0, &replacement).unwrap();
    fs::rename(replacement, link).unwrap();
    assert!(matches!(
        LockedDirectory::acquire(&first.path()),
        Err(PersistFailure::Busy)
    ));
    writer
        .replace(&format::encode(&snapshot(5)).unwrap())
        .unwrap();
    assert_eq!(on_disk(&first), 5);
    assert_eq!(on_disk(&second), 9);
    assert_eq!(fs::read(&residue).unwrap(), b"in flight");
    let result = write(
        &path,
        &format::encode(&snapshot(6)).unwrap(),
        &Written::At(5),
        6,
    );
    assert_eq!(result, Ok(Persisted::Preserved));
    assert_eq!(on_disk(&second), 9);
}

#[tokio::test]
async fn delayed_first_writer_keeps_another_writers_newer_publication() {
    let directory = Directory::new();
    let slow = Persister::new(directory.open());
    let fast = Persister::new(directory.open());
    slow.offer(snapshot(1));
    let (selected, resume) = slow.pause_before_submission();
    let slow_attempt = slow.attempt(deadline());
    tokio::pin!(slow_attempt);
    tokio::select! {
        () = async { selected.await.unwrap(); } => {}
        _ = &mut slow_attempt => panic!("write completed before release"),
    }
    fast.offer(snapshot(2));
    assert_eq!(fast.attempt(deadline()).await, Ok(Persisted::Written));
    resume.send(()).unwrap();
    assert_eq!(slow_attempt.await, Ok(Persisted::Preserved));
    assert_eq!(on_disk(&directory), 2);
    fast.offer(snapshot(2));
    assert_eq!(fast.attempt(deadline()).await, Ok(Persisted::Idle));
    assert_eq!(on_disk(&directory), 2);
}

#[tokio::test]
async fn a_byte_identical_replacement_spends_the_first_write_exception() {
    let directory = Directory::new();
    let before = snapshot(7);
    let bytes = format::encode(&before).unwrap();
    std::fs::write(directory.path().file(), &bytes).unwrap();
    let slow = Persister::new(directory.open());
    let fast = Persister::new(directory.open());
    let mut divergent = before.clone();
    divergent.manifest_digest = [1; 32];
    slow.offer(divergent);
    fast.offer(before);
    assert_eq!(fast.attempt(deadline()).await, Ok(Persisted::Written));
    assert_eq!(slow.attempt(deadline()).await, Ok(Persisted::Preserved));
    assert_eq!(std::fs::read(directory.path().file()).unwrap(), bytes);
}

#[tokio::test]
async fn retry_compares_again_after_a_destination_becomes_unreadable() {
    let directory = Directory::new();
    let path = directory.path().file();
    let copy = path.with_extension("saved");
    std::fs::write(&path, format::encode(&snapshot(8)).unwrap()).unwrap();
    let writer = Persister::new(directory.open());
    writer.offer(snapshot(2));
    std::fs::rename(&path, &copy).unwrap();
    std::os::unix::fs::symlink(&path, &path).unwrap();
    assert_eq!(writer.attempt(deadline()).await, Err(PersistFailure::Io));
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(copy, &path).unwrap();
    std::fs::write(&path, format::encode(&snapshot(9)).unwrap()).unwrap();
    assert_eq!(writer.attempt(deadline()).await, Ok(Persisted::Preserved));
    assert_eq!(on_disk(&directory), 9);
}
