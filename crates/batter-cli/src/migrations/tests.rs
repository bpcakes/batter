use super::{Action, Arguments, discard_verified, publish, retire_loose};
use crate::private_directory;
use batter_migrations::Catalog;
use std::{fs, io};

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
    let recovery = private_directory(".batter-recovery-").tempdir_in(parent.path())?;
    let saved = recovery.path().join("1_initial.sql");

    let edit = parent.path().join("edit");
    fs::write(&edit, b"SELECT 2;")?;
    fs::rename(edit, &source)?;
    let err = retire_loose(&root, recovery, &original, &pending).expect_err("editor replacement");
    assert!(
        err.to_string().contains(&saved.display().to_string()),
        "{err}"
    );
    assert_eq!(fs::read(saved)?, b"SELECT 2;", "retain the replacement");
    Ok(())
}

#[test]
fn pack_published_after_loading_stops_a_stale_packer() -> anyhow::Result<()> {
    let parent = tempfile::tempdir()?;
    let root = parent.path().join("migrations");
    let release = parent.path().join("release");
    for bundle in [&root, &release] {
        fs::create_dir(bundle)?;
        Catalog::init(bundle)?;
        fs::write(bundle.join("1_initial.sql"), b"SELECT 1;")?;
    }
    fs::write(root.join("2_next.sql"), b"SELECT 2;")?;
    let original = Catalog::load(&root)?;
    let stale = original.prepare_pack(&original, &"2".repeat(40))?;
    let concurrent = original.prepare_pack(&Catalog::load(&release)?, &"1".repeat(40))?;
    fs::remove_dir_all(release)?;
    publish(&root, &original, &concurrent)?;

    let err = publish(&root, &original, &stale).expect_err("stale inventory");
    assert!(
        err.to_string().contains("inventory changed during packing"),
        "{err}"
    );
    assert_eq!(
        fs::read(root.join("history.json"))?,
        concurrent.inventory,
        "keep the concurrent inventory"
    );
    assert_eq!(
        Catalog::load(&root)?.packs(),
        [concurrent.pack],
        "publish no second pack"
    );
    assert_eq!(
        fs::read(root.join("2_next.sql"))?,
        b"SELECT 2;",
        "keep loose"
    );
    assert_eq!(fs::read_dir(parent.path())?.count(), 1, "leave no staging");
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

#[cfg(unix)]
#[test]
fn snapshot_root_is_private_on_creation() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = private_directory("batter-snapshot-").tempdir()?;
    let permissions = fs::metadata(dir.path())?.permissions();
    assert_eq!(permissions.mode() & 0o077, 0, "owner access only");
    Ok(())
}

#[test]
fn output_commands_report_a_failed_final_flush() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("1_test.sql"), "SELECT 1;\nSELECT 2;")?;
    Catalog::init(root.path())?;
    for command in [
        Action::List {
            json: false,
            archived: false,
        },
        Action::List {
            json: true,
            archived: false,
        },
        Action::Show {
            version: 1,
            up: true,
            down: false,
        },
        Action::Search {
            text: "SELECT".into(),
            limit: Some(1),
        },
        Action::Verify { base: None },
    ] {
        let mut destination = [];
        let writer = io::BufWriter::new(&mut destination[..]);
        let args = Arguments {
            dir: root.path().into(),
            at: None,
            command,
        };
        let error = args.execute(writer).expect_err("flush to full destination");
        assert_eq!(
            error
                .downcast_ref::<io::Error>()
                .expect("write failure")
                .kind(),
            io::ErrorKind::WriteZero,
            "report short output"
        );
    }
    Ok(())
}
