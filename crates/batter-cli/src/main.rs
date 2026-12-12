//! Run the Batter developer tools.

fn main() -> std::process::ExitCode {
    std::panic::set_hook(batter_core::redacting_panic_hook());
    batter_cli::run(std::env::args_os(), std::env::vars_os().map(|(key, _)| key))
}
