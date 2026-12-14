//! Catalog invariants and SQLx parity.

#[cfg(feature = "pack")]
use batter_migrations::Direction;
use batter_migrations::{Catalog, Error, embed};
#[cfg(feature = "pack")]
use sqlx::migrate::MigrationSource;
use std::fs;
use tempfile::{TempDir, tempdir};

#[cfg(feature = "pack")]
const REV: &str = "1111111111111111111111111111111111111111";
const SQL: &str = "-- no-transaction\r\nSELECT '☀';\r\n";

fn release() -> TempDir {
    let dir = tempdir().expect("create release");
    for (name, sql) in [
        ("003_tea_time.up.sql", SQL),
        ("003_tea_time.down.sql", "SELECT 2;"),
        ("10_coffee.sql", "SELECT 3;\n"),
        ("20_no_rollback.up.sql", "SELECT 4;\n"),
    ] {
        fs::write(dir.path().join(name), sql).expect("write migration");
    }
    dir
}

#[cfg(feature = "pack")]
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

#[cfg(feature = "pack")]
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

#[cfg(feature = "pack")]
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

#[cfg(feature = "pack")]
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
fn ignored_os_metadata_is_safe_before_and_after_adoption() -> std::io::Result<()> {
    let dir = release();
    let root = dir.path();
    fs::write(root.join(".DS_Store"), [0xff])?;
    let legacy = Catalog::plain(root).expect("ignore regular metadata");
    Catalog::init(root).expect("adopt with ignored metadata");
    let current = Catalog::load(root).expect("read with ignored metadata");
    current.verify_repack(&legacy).expect("identical SQL");
    assert!(
        legacy.verify_repack(&current).is_err(),
        "keep the adopted inventory"
    );
    Ok(())
}

#[test]
fn legacy_filter_does_not_silently_relax_the_adopted_layout() -> std::io::Result<()> {
    let dir = release();
    let root = dir.path();
    fs::write(root.join("notes.txt"), [0xff])?;
    assert!(
        Catalog::plain(root).is_ok(),
        "pre-adoption SQLx ignored notes"
    );
    assert!(
        Catalog::init(root).is_err(),
        "reject before creating an unusable inventory"
    );
    assert!(!root.join("history.json").exists(), "no partial adoption");
    for name in ["history", "history.json", "oops.sql"] {
        let path = root.join(name);
        fs::write(&path, "")?;
        assert!(Catalog::plain(root).is_err(), "reject {name}");
        fs::remove_file(path)?;
    }
    Ok(())
}

#[test]
fn bundle_case_alias_is_rejected_before_touching_output() -> std::io::Result<()> {
    let dir = release();
    let root = dir.path();
    Catalog::init(root).expect("initialize");
    let out = tempdir()?;
    let expression = out.path().join("ledger.rs");
    let original = out.path().join("batter-ledger/original.sql");
    fs::create_dir(out.path().join("batter-ledger"))?;
    fs::write(&expression, "original expression")?;
    fs::write(&original, "original SQL")?;
    assert!(
        embed(root, "Ledger", out.path()).is_err(),
        "reject case alias"
    );
    assert_eq!(
        fs::read_to_string(expression)?,
        "original expression",
        "keep expression"
    );
    assert_eq!(
        fs::read_to_string(original)?,
        "original SQL",
        "keep catalog"
    );
    assert!(
        !out.path()
            .read_dir()?
            .any(|entry| entry.unwrap().file_name() == "Ledger.rs"),
        "no alias output"
    );
    Ok(())
}

#[cfg(feature = "pack")]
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

#[cfg(unix)]
#[test]
fn rejects_links() {
    let dir = release();
    std::os::unix::fs::symlink("10_coffee.sql", dir.path().join("21_link.sql")).unwrap();
    assert!(
        Catalog::plain(dir.path()).is_err(),
        "reject symlinked migrations"
    );
    fs::remove_file(dir.path().join("21_link.sql")).unwrap();
    std::os::unix::fs::symlink("10_coffee.sql", dir.path().join("notes.txt")).unwrap();
    assert!(
        Catalog::plain(dir.path()).is_err(),
        "reject linked metadata"
    );
}

#[cfg(feature = "pack")]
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

#[cfg(unix)]
#[test]
fn rejects_linked_roots_with_trailing_separators() {
    let parent = tempdir().expect("create workspace");
    let target = parent.path().join("real");
    fs::create_dir(&target).expect("create target bundle");
    fs::write(target.join("1_init.sql"), "SELECT 1;\n").expect("write migration");
    let link = parent.path().join("migrations");
    std::os::unix::fs::symlink(&target, &link).expect("symlink bundle root");

    let spellings = [
        link.clone(),
        std::path::PathBuf::from(format!("{}/", link.display())),
        link.join("."),
    ];
    for root in &spellings {
        assert!(
            Catalog::plain(root).is_err(),
            "reject linked root {}",
            root.display()
        );
        assert!(
            Catalog::init(root).is_err(),
            "refuse init on linked root {}",
            root.display()
        );
        assert!(
            !target.join("history.json").exists(),
            "init must leave target untouched for {}",
            root.display()
        );
    }

    Catalog::init(&target).expect("init real bundle");
    let out = tempdir().expect("create build output");
    for root in &spellings {
        assert!(
            Catalog::load(root).is_err(),
            "reject adopted linked root {}",
            root.display()
        );
        assert!(
            embed(root, "linked", out.path()).is_err(),
            "refuse embed on linked root {}",
            root.display()
        );
    }
}

#[test]
fn distinguishes_filesystem_inventory_and_layout_failures() -> std::io::Result<()> {
    let dir = release();
    let root = dir.path();
    let missing = root.join("absent");
    assert!(
        matches!(Catalog::load(&missing), Err(Error::Io {path, source})
            if path == missing && source.kind() == std::io::ErrorKind::NotFound),
        "retain the failed path and cause"
    );
    fs::write(root.join("history.json"), "{")?;
    assert!(
        matches!(Catalog::load(root), Err(Error::Inventory(_))),
        "invalid JSON"
    );
    fs::write(root.join("history.json"), r#"{"format":2,"packs":[]}"#)?;
    assert!(
        matches!(Catalog::load(root), Err(Error::Integrity(_))),
        "unsupported format"
    );
    assert!(
        matches!(Catalog::plain(root), Err(Error::Validation(_))),
        "reserved path"
    );
    Ok(())
}

#[cfg(feature = "pack")]
#[test]
fn reload_reuses_only_verified_packs_and_rereads_loose_sql() -> anyhow::Result<()> {
    let dir = packed();
    let root = dir.path();
    let before = Catalog::load(root)?;
    fs::write(root.join("1_late.sql"), "changed")?;
    let after = before.reload(root)?;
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
        matches!(before.reload(root), Err(Error::Integrity(_))),
        "changed member count"
    );
    fs::write(&inventory, bytes)?;
    fs::write(
        root.join("history").join(before.packs()[0].filename()),
        b"corrupt",
    )?;
    assert!(
        matches!(before.reload(root), Err(Error::DigestMismatch(_))),
        "same path, corrupt bytes"
    );
    Ok(())
}
