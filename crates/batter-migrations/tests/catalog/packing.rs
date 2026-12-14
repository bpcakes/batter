use super::{SQL, release};
use batter_migrations::{Catalog, Direction, Error};
use sqlx::migrate::MigrationSource;
use std::fs;
use tempfile::{TempDir, tempdir};

const REV: &str = "1111111111111111111111111111111111111111";

fn packed() -> TempDir {
    let source = release();
    let dir = source.path();
    let old = Catalog::plain(dir).expect("read release");
    Catalog::init(dir).expect("initialize catalog");
    fs::write(dir.join("1_late.sql"), "SELECT 1;").expect("write late migration");
    let before = Catalog::load(dir).expect("read loose directory");
    let change = before.prepare_pack(&old, REV).expect("prepare pack");
    let again = before.prepare_pack(&old, REV).expect("repeat pack");
    assert_eq!(
        change.pack(),
        again.pack(),
        "deterministic metadata and digest"
    );
    let published = change.publish(dir).expect("publish pack");
    assert_eq!(&published, again.pack(), "publish the prepared pack");
    let after = Catalog::load(dir).expect("read packed directory");
    after
        .verify_repack(&before)
        .expect("verify storage-only change");
    after
        .verify_release(0, &old)
        .expect("correct release attribution");
    assert!(
        after.verify_release(0, &before).is_err(),
        "a later release also contains the late migration"
    );
    assert!(
        after.prepare_pack(&old, REV).is_err(),
        "empty repacks should fail"
    );
    source
}

#[cfg(unix)]
#[test]
fn publication_rejects_linked_roots_before_resolving_or_staging() -> anyhow::Result<()> {
    let dir = packed();
    let catalog = Catalog::load(dir.path())?;
    let workspace = tempdir()?;
    let target = workspace.path().join("empty");
    let link = workspace.path().join("migrations");
    let dangling = workspace.path().join("dangling");
    fs::create_dir(&target)?;
    std::os::unix::fs::symlink(&target, &link)?;
    std::os::unix::fs::symlink(workspace.path().join("missing"), &dangling)?;
    for root in [link.clone(), link.join(""), link.join("."), dangling] {
        let pending = catalog.prepare_pack(&catalog, &"2".repeat(40))?;
        let result = pending.publish(&root);
        assert!(
            matches!(result, Err(Error::Validation(_))),
            "reject {} before resolving the link or staging a missing pack: {result:?}",
            root.display()
        );
    }
    Ok(())
}

#[tokio::test]
async fn sqlx_resolves_identical_migrations_after_export() {
    let original = release();
    fs::write(original.path().join("1_late.sql"), "SELECT 1;").unwrap();
    let dir = packed();
    let catalog = Catalog::load(dir.path()).unwrap();
    let names: Vec<_> = catalog.files().map(|file| file.version()).collect();
    assert_eq!(
        names,
        [1, 3, 3, 10, 20],
        "loose and archived versions sort together"
    );
    let export = tempdir().unwrap();
    let flat = export.path().join("sql");
    catalog.export(&flat).unwrap();
    assert!(
        catalog.export(&flat).is_err(),
        "never overwrite a directory"
    );
    let expected = original.path().resolve().await.unwrap();
    let actual = flat.as_path().resolve().await.unwrap();
    assert_eq!(actual.len(), expected.len(), "preserve all directions");
    for (old, new) in expected.iter().zip(actual) {
        assert_eq!(old, &new, "preserve version and type");
        assert_eq!(
            old.sql.as_str(),
            new.sql.as_str(),
            "preserve original UTF-8 bytes"
        );
        assert_eq!(old.description, new.description, "preserve descriptions");
        assert_eq!(old.checksum, new.checksum, "preserve checksums");
        assert_eq!(old.no_tx, new.no_tx, "preserve transaction mode");
    }
    assert_eq!(
        catalog.get(3, Direction::Up).unwrap().sql(),
        SQL,
        "preserve CRLF"
    );
    assert!(
        catalog.get(3, Direction::Down).unwrap().pack().is_some(),
        "pair stays packed"
    );
}

#[test]
fn rejects_missing_corrupt_extra_or_replaced_history() {
    let dir = packed();
    let root = dir.path();
    let old = Catalog::load(root).unwrap();
    let manifest = root.join("history.json");
    let bytes = fs::read(&manifest).unwrap();
    let pack = root.join("history").join(old.packs()[0].filename());
    let archive = fs::read(&pack).unwrap();
    fs::write(root.join("history/unlisted"), b"").unwrap();
    assert!(Catalog::load(root).is_err(), "reject unexpected files");
    fs::remove_file(root.join("history/unlisted")).unwrap();
    fs::write(&pack, &archive[..archive.len() / 2]).unwrap();
    assert!(Catalog::load(root).is_err(), "reject corrupt history");
    fs::remove_file(&pack).unwrap();
    assert!(Catalog::load(root).is_err(), "reject a missing pack");
    fs::write(&pack, archive).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["packs"][0]["files"] = 2.into();
    fs::write(&manifest, value.to_string()).unwrap();
    assert!(Catalog::load(root).is_err(), "reject wrong member count");
    value["packs"][0]["files"] = 4.into();
    value["packs"][0]["revision"] = "2".repeat(40).into();
    fs::write(&manifest, value.to_string()).unwrap();
    let other = Catalog::load(root).unwrap();
    assert!(
        other.verify_repack(&old).is_err(),
        "pack metadata is append-only"
    );
    fs::remove_dir_all(root.join("history")).unwrap();
    fs::remove_file(manifest).unwrap();
    assert!(
        Catalog::load(root).is_err(),
        "losing all history must fail the build"
    );
}

#[test]
fn validates_names_directions_utf8_and_cross_source_collisions() {
    for name in [
        "oops.sql",
        "1_a.down.sql",
        "03_tea_time.sql",
        "3_b.down.sql",
        "003_tea_time.up.sql",
        "20_no_rollback.down.sql",
        "10_tea.sql",
        "99_bad name.sql",
    ] {
        let dir = packed();
        fs::write(dir.path().join(name), SQL).unwrap();
        assert!(Catalog::load(dir.path()).is_err(), "reject {name}");
    }
    let dir = release();
    fs::write(dir.path().join("4_invalid.sql"), [0xff]).unwrap();
    assert!(Catalog::plain(dir.path()).is_err(), "reject invalid UTF-8");
}

#[test]
fn release_must_match_exact_live_files() {
    let dir = release();
    let root = dir.path();
    let release = Catalog::plain(root).unwrap();
    Catalog::init(root).unwrap();
    assert!(Catalog::init(root).is_err(), "never replace an inventory");
    let file = root.join("20_no_rollback.up.sql");
    fs::write(&file, "select 4;").unwrap();
    assert!(
        Catalog::load(root)
            .unwrap()
            .prepare_pack(&release, REV)
            .is_err(),
        "edited bytes"
    );
    fs::remove_file(&file).unwrap();
    assert!(
        Catalog::load(root)
            .unwrap()
            .prepare_pack(&release, REV)
            .is_err(),
        "deleted file"
    );
    fs::write(&file, "SELECT 4;\n").unwrap();
    fs::write(root.join("20_no_rollback.down.sql"), "SELECT 5;").unwrap();
    let current = Catalog::load(root).unwrap();
    assert!(
        current.prepare_pack(&release, REV).is_err(),
        "up and down must stay together"
    );
    assert!(
        current.verify_repack(&release).is_err(),
        "packing never adds SQL"
    );
}

#[test]
fn rejects_valid_pack_substituted_under_original_digest() {
    let dir = packed();
    let root = dir.path();
    let original = Catalog::load(root).expect("load packed bundle");
    let pack = root.join("history").join(original.packs()[0].filename());

    let other = release();
    fs::write(other.path().join("10_coffee.sql"), "SELECT 99;\n").expect("edit replacement");
    Catalog::init(other.path()).expect("adopt replacement");
    let replacement = Catalog::load(other.path()).expect("read replacement");
    let alternate = replacement
        .prepare_pack(&replacement, REV)
        .expect("prepare canonical replacement pack")
        .publish(other.path())
        .expect("publish replacement");
    assert_eq!(
        alternate.files(),
        original.packs()[0].files(),
        "keep identical member count"
    );
    assert_ne!(
        alternate.sha256(),
        original.packs()[0].sha256(),
        "produce distinct digest"
    );

    fs::copy(
        other.path().join("history").join(alternate.filename()),
        &pack,
    )
    .expect("substitute valid canonical pack");
    let error = Catalog::load(root).expect_err("reject substituted pack");
    assert!(
        matches!(error, Error::DigestMismatch(_)),
        "expected digest mismatch, got {error}"
    );
}

#[test]
fn reload_reuses_only_verified_packs_and_rereads_loose_sql() -> anyhow::Result<()> {
    let dir = packed();
    let root = dir.path();
    let before = Catalog::load(root)?;
    fs::write(root.join("1_late.sql"), "changed")?;
    let after = before.load_reusing_packs(root)?;
    assert_eq!(
        after.get(1, Direction::Up).unwrap().sql(),
        "changed",
        "fresh loose SQL"
    );
    for direction in [Direction::Up, Direction::Down] {
        assert!(
            std::ptr::eq(
                before.get(3, direction).unwrap(),
                after.get(3, direction).unwrap()
            ),
            "share previously validated members"
        );
    }
    let inventory = root.join("history.json");
    let bytes = fs::read(&inventory)?;
    let mut json: serde_json::Value = serde_json::from_slice(&bytes)?;
    json["packs"][0]["files"] = 1.into();
    fs::write(&inventory, json.to_string())?;
    assert!(
        matches!(before.load_reusing_packs(root), Err(Error::Integrity(_))),
        "changed member count"
    );
    fs::write(&inventory, bytes)?;
    fs::write(
        root.join("history").join(before.packs()[0].filename()),
        b"corrupt",
    )?;
    assert!(
        matches!(
            before.load_reusing_packs(root),
            Err(Error::DigestMismatch(_))
        ),
        "same path, corrupt bytes"
    );
    Ok(())
}
