//! Concurrent opens and delayed first writes to the same cache.

use super::*;

/// A delayed first publication must compare under the directory lock, even
/// when the path was empty at startup.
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

/// Both writers open the same pre-restore file. The winner republishes its
/// exact bytes by rename; the delayed writer offers different contents at
/// the same version. A contents-only startup check would overwrite the winner.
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

/// An in-place edit to the inherited inode also invalidates the exception.
/// An unreadable path keeps the write pending until it can be compared.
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
