//! Batter developer commands, also callable from a consumer's pinned binary.

mod git;
mod migrations;

use clap::{Parser, Subcommand};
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
    about = "Manage complete SQLx migration bundles"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Manage one SQLx migration bundle.")]
    Migrations(migrations::Arguments),
}

/// Run the CLI with process arguments and return an exit code suitable for main.
pub fn run() -> ExitCode {
    let result = match Arguments::parse().command {
        Command::Migrations(args) => args.execute(std::io::stdout().lock()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("batter: {error:#}");
            ExitCode::FAILURE
        }
    }
}
