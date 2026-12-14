use super::{Action, Arguments};
use crate::private_directory;
use batter_migrations::Catalog;
use std::{fs, io};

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
