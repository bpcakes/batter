use super::{Action, Arguments, Inspect};
use crate::Arguments as Cli;
use batter_migrations::Catalog;
use clap::Parser;
use std::{fs, io};

#[test]
fn output_commands_report_a_failed_final_flush() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("1_test.sql"), "SELECT 1;\nSELECT 2;")?;
    Catalog::init(root.path())?;
    for command in [
        Action::List {
            inspect: Inspect::default(),
            json: false,
            archived: false,
        },
        Action::List {
            inspect: Inspect::default(),
            json: true,
            archived: false,
        },
        Action::List {
            inspect: Inspect::default(),
            json: true,
            archived: true,
        },
        Action::Show {
            inspect: Inspect::default(),
            version: 1,
            up: true,
            down: false,
        },
        Action::Search {
            inspect: Inspect::default(),
            text: "SELECT".into(),
            limit: Some(1),
        },
        Action::Verify {
            inspect: Inspect::default(),
            base: None,
        },
    ] {
        let mut destination = [];
        let writer = io::BufWriter::new(&mut destination[..]);
        let args = Arguments {
            dir: root.path().into(),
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

#[test]
fn mutating_subcommands_do_not_accept_at_flag() {
    for argv in [
        vec!["batter", "migrations", "init", "--at", "HEAD"],
        vec![
            "batter",
            "migrations",
            "pack",
            "--revision",
            "HEAD",
            "--at",
            "HEAD",
        ],
    ] {
        assert!(
            Cli::try_parse_from(&argv).is_err(),
            "reject --at on mutating subcommand {argv:?}"
        );
    }
}
