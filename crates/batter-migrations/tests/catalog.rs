//! Catalog invariants and SQLx parity.

#[cfg(feature = "pack")]
#[path = "catalog/packing.rs"]
mod packing;

use batter_migrations::{Catalog, Error, embed};
use std::fs;
use tempfile::{TempDir, tempdir};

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
fn overlapping_publication_is_retryable_but_abandoned_history_is_corrupt() -> anyhow::Result<()> {
    let dir = release();
    let root = dir.path();
    Catalog::init(root)?;
    let directory = fs::File::open(root)?;
    directory.lock_shared()?;
    let before = Catalog::load(root)?;
    directory.unlock()?;
    directory.lock()?;
    fs::create_dir(root.join("history"))?;
    fs::write(root.join("history/unlisted.tar.zst"), b"staged")?;
    for result in [
        Catalog::load(root),
        Catalog::archived(root),
        before.reload(root),
    ] {
        assert!(
            matches!(result, Err(Error::InventoryChanged)),
            "publisher still holds the directory: {result:?}"
        );
    }
    drop(directory);
    assert!(
        matches!(Catalog::load(root), Err(Error::Integrity(_))),
        "unlisted pack without an active publisher"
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
    for (index, root) in spellings.iter().enumerate() {
        assert!(
            Catalog::load(root).is_err(),
            "reject adopted linked root {}",
            root.display()
        );
        let name = format!("linked_{index}");
        assert!(
            matches!(embed(root, &name, out.path()), Err(Error::Validation(_))),
            "refuse embed on linked root {}",
            root.display()
        );
        embed(&target, &name, out.path()).expect("invalid input must leave the name available");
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
