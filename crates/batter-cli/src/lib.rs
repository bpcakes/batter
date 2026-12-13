//! Batter developer commands, also callable from a consumer's pinned binary.

mod git;
mod migrations;
mod schema;

use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::process::ExitCode;

fn private_directory(prefix: &str) -> tempfile::Builder<'_, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
}

#[derive(Parser)]
#[command(
    name = "batter",
    version,
    about = "Inspect SQLx migrations and current PostgreSQL schemas"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Manage one SQLx migration bundle.")]
    Migrations(migrations::Arguments),
    #[command(about = "Inspect the current PostgreSQL schema offline")]
    Schema(schema::Arguments),
}

/// Run with the executable's arguments and inherited variable names.
/// The setup command filters database settings without receiving their values here.
pub fn run(
    args: impl IntoIterator<Item = OsString>,
    keys: impl Iterator<Item = OsString>,
) -> ExitCode {
    let result = match Arguments::parse_from(args).command {
        Command::Migrations(args) => args.execute(),
        Command::Schema(args) => args.execute(keys),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("batter: {error:#}");
            ExitCode::FAILURE
        }
    }
}
