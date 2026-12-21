//! Catalog invariants and SQLx parity.

#[cfg(feature = "pack")]
#[path = "catalog/packing.rs"]
mod packing;

use batter_migrations::{
    ArchivedCatalog, BundleSource, Catalog, Embedder, EntryKind, Error, SourceEntry,
};
use std::collections::BTreeMap;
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
fn os_and_editor_files_are_ignored_before_and_after_adoption() -> std::io::Result<()> {
    let dir = release();
    let root = dir.path();
    for name in [
        ".DS_Store",
        ".10_coffee.sql.swp",
        "10_coffee.sql~",
        "10_coffee.sql.orig",
    ] {
        fs::write(root.join(name), [0xff])?;
    }
    let legacy = Catalog::plain(root).expect("ignore regular metadata");
    Catalog::init(root).expect("adopt with ignored metadata");
    fs::create_dir(root.join("history"))?;
    fs::write(root.join("history/.DS_Store"), [0xff])?;
    fs::write(root.join("history/.gitkeep"), "")?;
    let current = Catalog::load(root).expect("read with ignored metadata");
    current.verify_repack(&legacy).expect("identical SQL");
    fs::write(root.join("history/10_coffee.sql~"), "")?;
    assert!(
        matches!(Catalog::load(root), Err(Error::Integrity(_))),
        "history stays closed to everything but its packs"
    );
    fs::remove_file(root.join("history/10_coffee.sql~"))?;
    fs::remove_file(root.join("history/.DS_Store"))?;
    fs::create_dir(root.join("history/.DS_Store"))?;
    assert!(
        matches!(Catalog::load(root), Err(Error::Integrity(_))),
        "only regular files are ignored"
    );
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
    assert!(
        matches!(Catalog::load(root), Err(Error::InventoryChanged)),
        "publisher still holds the directory during load"
    );
    assert!(
        matches!(ArchivedCatalog::load(root), Err(Error::InventoryChanged)),
        "publisher still holds the directory during archived load"
    );
    assert!(
        matches!(
            before.load_reusing_packs(root),
            Err(Error::InventoryChanged)
        ),
        "publisher still holds the directory during reload"
    );
    drop(directory);
    assert!(
        matches!(Catalog::load(root), Err(Error::Integrity(_))),
        "unlisted pack without an active publisher"
    );
    Ok(())
}

#[test]
fn invalid_sql_blocks_adoption_and_plain_bundles_reject_history_paths() -> std::io::Result<()> {
    let dir = release();
    let root = dir.path();
    let invalid = root.join("oops.sql");
    fs::write(&invalid, "")?;
    assert!(
        Catalog::init(root).is_err(),
        "reject before creating an unusable inventory"
    );
    assert!(!root.join("history.json").exists(), "no partial adoption");
    fs::remove_file(invalid)?;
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
    let mut embedder = Embedder::new(env!("CARGO_MANIFEST_DIR"), out.path()).expect("embedder");
    assert!(embedder.embed(root, "Ledger").is_err(), "reject case alias");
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
    let mut embedder = Embedder::new(env!("CARGO_MANIFEST_DIR"), out.path()).expect("embedder");
    for (index, root) in spellings.iter().enumerate() {
        assert!(
            Catalog::load(root).is_err(),
            "reject adopted linked root {}",
            root.display()
        );
        let name = format!("linked_{index}");
        assert!(
            matches!(embedder.embed(root, &name), Err(Error::Validation(_))),
            "refuse embed on linked root {}",
            root.display()
        );
        embedder
            .embed(&target, &name)
            .expect("invalid input must leave the name available");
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

#[test]
fn custom_bundle_source_loads_without_reading_ignored_files() {
    struct MemorySource {
        root: BTreeMap<String, (EntryKind, Option<Vec<u8>>)>,
    }

    impl BundleSource for MemorySource {
        fn root_entry_kind(&self, name: &str) -> Result<Option<EntryKind>, Error> {
            Ok(self.root.get(name).map(|(kind, _)| *kind))
        }

        fn root_entries(&self) -> Result<Vec<SourceEntry>, Error> {
            Ok(self
                .root
                .iter()
                .map(|(name, (kind, _))| SourceEntry::new(name.clone(), *kind))
                .collect())
        }

        fn history_entries(&self) -> Result<Vec<SourceEntry>, Error> {
            Ok(Vec::new())
        }

        fn read_root_file(&self, name: &str) -> Result<Vec<u8>, Error> {
            let bytes = self
                .root
                .get(name)
                .and_then(|(_, data)| data.clone())
                .unwrap_or_else(|| panic!("unexpected read of {name}"));
            Ok(bytes)
        }

        fn read_history_file(&self, name: &str, _limit: u64) -> Result<Vec<u8>, Error> {
            panic!("unexpected history read of {name}")
        }
    }

    let plain = MemorySource {
        root: BTreeMap::from([
            (
                "1_init.sql".to_owned(),
                (EntryKind::File, Some(b"SELECT 1;".to_vec())),
            ),
            ("huge.bin".to_owned(), (EntryKind::File, None)),
        ]),
    };
    let loaded = Catalog::plain_from(&plain).expect("plain load skips non-SQL");
    assert_eq!(loaded.files().len(), 1, "one SQL file");

    let adopted = MemorySource {
        root: BTreeMap::from([
            (
                "history.json".to_owned(),
                (
                    EntryKind::File,
                    Some(br#"{"format":1,"packs":[]}"#.to_vec()),
                ),
            ),
            (
                "1_init.sql".to_owned(),
                (EntryKind::File, Some(b"SELECT 1;".to_vec())),
            ),
            ("huge.bin".to_owned(), (EntryKind::File, None)),
        ]),
    };
    let full = Catalog::load_from(&adopted).expect("adopted load skips non-SQL");
    assert_eq!(full.files().len(), 1, "one SQL file in adopted bundle");
    let archived = ArchivedCatalog::load_from(&adopted).expect("archived view");
    assert_eq!(archived.files().len(), 0, "no archived packs yet");
    assert!(archived.packs().is_empty(), "empty inventory");
}

#[test]
fn init_acquires_the_exclusive_directory_lock() -> anyhow::Result<()> {
    let dir = release();
    let root = dir.path();
    let guard = fs::File::open(root)?;
    guard.lock_shared()?;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = entered_tx.send(());
            let _ = done_tx.send(Catalog::init(root));
        });
        entered_rx.recv().expect("worker started");
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "init must wait for shared readers to release the bundle lock"
        );
        drop(guard);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("init finishes after lock release")
            .expect("init succeeds");
    });
    assert!(root.join("history.json").is_file(), "created history.json");
    Ok(())
}
