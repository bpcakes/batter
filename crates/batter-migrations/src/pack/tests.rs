use super::{discard_verified, install, private_directory};
use crate::{Catalog, Error};
use std::{fs, io};

#[test]
fn unadopted_catalog_cannot_prepare_a_publication() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("1_initial.sql"), b"SELECT 1;")?;
    let plain = Catalog::plain(dir.path())?;
    assert!(
        matches!(
            plain.prepare_pack(&plain, &"1".repeat(40)),
            Err(Error::NotAdopted)
        ),
        "require an adopted source"
    );
    Ok(())
}

#[test]
fn changed_file_claimed_before_comparison_survives_cleanup() -> anyhow::Result<()> {
    let parent = tempfile::tempdir()?;
    let root = parent.path().join("migrations");
    fs::create_dir(&root)?;
    Catalog::init(&root)?;
    let source = root.join("1_initial.sql");
    fs::write(&source, b"SELECT 1;")?;
    let original = Catalog::load(&root)?;
    let pending = original.prepare_pack(&original, &"1".repeat(40))?;
    let recovery = private_directory(parent.path(), ".batter-recovery-")?;
    let saved = recovery.path().join("1_initial.sql");
    let edit = parent.path().join("edit");
    fs::write(&edit, b"SELECT 2;")?;
    fs::rename(edit, &source)?;
    let err = pending
        .retire_loose(&root, recovery)
        .expect_err("editor replacement");
    assert!(
        matches!(err, Error::Recovery {path, ..} if path == saved),
        "report the recovery path"
    );
    assert_eq!(fs::read(saved)?, b"SELECT 2;", "retain the replacement");
    Ok(())
}

#[test]
fn failed_first_rename_leaves_no_recovery_directory() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    Catalog::init(root.path())?;
    let source = root.path().join("1_initial.sql");
    fs::write(&source, b"SELECT 1;")?;
    let original = Catalog::load(root.path())?;
    let pending = original.prepare_pack(&original, &"1".repeat(40))?;
    let recovery = private_directory(root.path(), ".batter-recovery-")?;
    let path = recovery.path().to_owned();
    fs::remove_file(source)?;
    assert!(
        matches!(
            pending.retire_loose(root.path(), recovery),
            Err(Error::Io { .. })
        ),
        "source disappeared"
    );
    assert!(!path.exists(), "clean up empty recovery");
    Ok(())
}

#[test]
fn failed_inventory_replacement_withdraws_the_pack_so_a_retry_succeeds() -> anyhow::Result<()> {
    let parent = tempfile::tempdir()?;
    let root = parent.path().join("migrations");
    fs::create_dir(&root)?;
    Catalog::init(&root)?;
    fs::write(root.join("1_initial.sql"), b"SELECT 1;")?;
    let original = Catalog::load(&root)?;
    let pending = original.prepare_pack(&original, &"1".repeat(40))?;
    let stage = private_directory(parent.path(), ".batter-stage-")?;
    pending.stage(&root, stage.path())?;
    fs::remove_file(stage.path().join("history.json"))?;
    let filename = pending.pack().filename();
    assert!(
        matches!(
            install(stage.path(), &root, &filename),
            Err(Error::Io { .. })
        ),
        "staged inventory disappeared"
    );
    assert!(
        !root.join("history").join(&filename).exists(),
        "no unlisted pack"
    );
    drop(stage);
    let published = pending.publish(&root)?;
    assert_eq!(
        Catalog::load(&root)?.packs(),
        [published],
        "retry publishes"
    );
    Ok(())
}

#[test]
fn saving_after_the_move_leaves_the_new_path_alone() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("1_initial.sql");
    let claimed = root.path().join("claimed");
    fs::write(&source, "SELECT 1;")?;
    fs::rename(&source, &claimed)?;
    fs::write(&source, "SELECT 2;")?;
    discard_verified(&claimed, "SELECT 1;").expect("matching claim");
    assert_eq!(fs::read(source)?, b"SELECT 2;", "new save survives");
    assert!(!claimed.exists(), "the verified claim was retired");
    Ok(())
}

#[test]
fn two_publishers_cannot_overwrite_each_others_inventory() -> anyhow::Result<()> {
    let parent = tempfile::tempdir()?;
    let root = parent.path().join("migrations");
    fs::create_dir(&root)?;
    Catalog::init(&root)?;
    fs::write(root.join("1_initial.sql"), b"SELECT 1;")?;
    let release = Catalog::load(&root)?;
    fs::write(root.join("2_next.sql"), b"SELECT 2;")?;
    let original = Catalog::load(&root)?;
    let first = original.prepare_pack(&release, &"1".repeat(40))?;
    let second = original.prepare_pack(&original, &"2".repeat(40))?;
    let results = std::thread::scope(|scope| {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let wait = barrier.clone();
        let path = &root;
        let worker = scope.spawn(move || {
            wait.wait();
            first.publish(path)
        });
        barrier.wait();
        let result = second.publish(path);
        (worker.join().unwrap(), result)
    });
    let published = match results {
        (Ok(pack), Err(Error::InventoryChanged)) | (Err(Error::InventoryChanged), Ok(pack)) => pack,
        other => panic!("expected one stale publisher: {other:?}"),
    };
    let current = Catalog::load(&root)?;
    current.verify_repack(&original)?;
    assert_eq!(
        root.join("2_next.sql").exists(),
        published.files() == 1,
        "retire only the winning release"
    );
    assert_eq!(
        current.packs(),
        [published],
        "preserve the winning inventory"
    );
    assert_eq!(
        fs::read_dir(parent.path())?.count(),
        1,
        "no staging or recovery files"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn staging_links_existing_packs_in_a_private_directory() -> anyhow::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let parent = tempfile::tempdir()?;
    let root = parent.path().join("migrations");
    fs::create_dir(&root)?;
    Catalog::init(&root)?;
    fs::write(root.join("1_initial.sql"), b"SELECT 1;")?;
    let original = Catalog::load(&root)?;
    let first = original
        .prepare_pack(&original, &"1".repeat(40))?
        .publish(&root)?;
    fs::write(root.join("2_next.sql"), b"SELECT 2;")?;
    let next = Catalog::load(&root)?;
    let pending = next.prepare_pack(&next, &"2".repeat(40))?;
    let stage = private_directory(parent.path(), ".batter-stage-")?;
    pending.stage(&root, stage.path())?;
    assert_eq!(
        fs::metadata(stage.path())?.permissions().mode() & 0o077,
        0,
        "owner access only"
    );
    let old = root.join("history").join(first.filename());
    let link = stage.path().join("history").join(first.filename());
    assert_eq!(
        fs::metadata(&old)?.ino(),
        fs::metadata(link)?.ino(),
        "hard link"
    );
    fs::write(&old, b"tampered")?;
    assert!(
        matches!(pending.publish(&root), Err(Error::DigestMismatch(_))),
        "validate the linked archive"
    );
    assert!(root.join("2_next.sql").exists(), "no retirement on failure");
    Ok(())
}
