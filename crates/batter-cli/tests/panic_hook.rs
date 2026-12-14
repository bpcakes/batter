//! Child-process redaction check for the CLI panic hook.

use std::process::Command;

const CHILD_ENV: &str = "BATTER_CLI_PANIC_HOOK_CHILD";
const SECRET_PAYLOAD: &str = "cli-panic-secret-sentinel";

#[test]
fn cli_redacting_panic_hook_omits_payload_in_child_process() {
    if std::env::var_os(CHILD_ENV).is_some() {
        std::panic::set_hook(batter_cli::redacting_panic_hook());
        panic!("{SECRET_PAYLOAD}");
    }

    let output = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "cli_redacting_panic_hook_omits_payload_in_child_process",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .output()
        .expect("spawn child process");

    assert!(
        !output.status.success(),
        "uncaught panic should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("a thread panicked at") && stderr.contains("; panic payload redacted"),
        "expected redacted panic line in stderr, got: {stderr:?}"
    );
    assert!(
        !stderr.contains(SECRET_PAYLOAD),
        "panic payload leaked to stderr: {stderr:?}"
    );
}
