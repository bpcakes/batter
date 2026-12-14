//! Batter developer commands, also callable from a consumer's pinned binary.

mod git;
mod migrations;
mod panic_hook;

pub use panic_hook::redacting_panic_hook;

use clap::{Parser, Subcommand};
use std::io::Write;
use std::process::ExitCode;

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
