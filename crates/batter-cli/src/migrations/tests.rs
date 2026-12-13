use super::{discard_verified, retire_loose, write_sql};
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
fn unterminated_sql_reports_a_failed_flush() {
    let mut destination = [];
    let writer = io::BufWriter::new(&mut destination[..]);
    let error = write_sql(writer, "SELECT 1;").expect_err("flush to full destination");
    assert_eq!(
        error.kind(),
        io::ErrorKind::WriteZero,
        "report short output"
    );
}
