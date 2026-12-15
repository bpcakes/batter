//! Batter developer commands, also callable from a consumer's pinned binary.

mod git;
mod migrations;
mod panic_hook;
mod schema;

pub use panic_hook::redacting_panic_hook;

use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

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

/// Run with the executable's arguments and inherited environment.
/// Disposable schema setup clears inherited `PG*` and `*DATABASE_URL` entries.
pub fn run(
    args: impl IntoIterator<Item = OsString>,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> ExitCode {
    let result = match Arguments::parse_from(args).command {
        Command::Migrations(args) => args.execute(std::io::stdout().lock()),
        Command::Schema(args) => args.execute(env, std::io::stdout()),
    };
    report_exit(result, &mut std::io::stderr())
}

fn report_exit(result: anyhow::Result<()>, stderr: &mut impl Write) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(stderr, "batter: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::report_exit;
    use std::process::ExitCode;

    #[test]
    fn unavailable_stderr_does_not_panic_on_error_exit() {
        let exit = report_exit(Err(anyhow::anyhow!("boom")), &mut &mut [][..]);
        assert_eq!(exit, ExitCode::FAILURE, "retain failure exit code");
    }
}
