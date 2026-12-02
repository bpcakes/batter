//! Verify that `explicit_connect_options` suppresses sensitive SQLx warnings
//! without touching the process-wide `tracing` dispatcher, so ordinary
//! `tracing/log` forwarding remains intact for caller events afterward.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    sync::{Mutex, OnceLock},
};

use batter_sqlx::low_level::explicit_connect_options;
use log::{Log, Metadata, Record};
use sqlx::ConnectOptions;

const PROBE_PASSFILE_ENV: &str = "BATTER_SQLX_LOGGING_PROBE_PASSFILE";

struct CapturingLogger {
    records: Mutex<Vec<String>>,
}

impl Log for CapturingLogger {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        self.records
            .lock()
            .unwrap()
            .push(format!("{} {}", record.target(), record.args()));
    }

    fn flush(&self) {}
}

fn logger() -> &'static CapturingLogger {
    static LOGGER: OnceLock<CapturingLogger> = OnceLock::new();
    LOGGER.get_or_init(|| CapturingLogger {
        records: Mutex::new(Vec::new()),
    })
}

#[test]
fn explicit_connect_options_suppresses_sensitive_diagnostics_and_preserves_log_bridge() {
    let Ok(passfile) = std::env::var(PROBE_PASSFILE_ENV) else {
        let dir = std::env::temp_dir().join(format!(
            "batter-sqlx-log-probe-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let passfile: PathBuf = dir.join("pgpass");
        fs::write(
            &passfile,
            "fixture_malformed_passfile\n*:*:*:*:fixturepgpasssecret\n",
        )
        .unwrap();
        fs::set_permissions(&passfile, fs::Permissions::from_mode(0o600)).unwrap();

        let mut command = Command::new(std::env::current_exe().unwrap());
        for name in [
            "PGHOSTADDR",
            "PGHOST",
            "PGPORT",
            "PGDATABASE",
            "PGUSER",
            "PGPASSWORD",
        ] {
            command.env_remove(name);
        }
        let output = command
            .args([
                "--exact",
                "explicit_connect_options_suppresses_sensitive_diagnostics_and_preserves_log_bridge",
                "--nocapture",
            ])
            .env_remove("PGOPTIONS")
            .env("HOME", &dir)
            .env("PGPASSFILE", &passfile)
            .env(PROBE_PASSFILE_ENV, &passfile)
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            output.status.success(),
            "child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    assert!(!passfile.is_empty());
    log::set_logger(logger()).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    let accepted = explicit_connect_options(
        "postgres://probe@127.0.0.1:5432/probe?fixture_unknown_key=fixture_query_value&options=-c%20statement_timeout%3D500ms",
    )
    .unwrap();
    assert_eq!(
        accepted.to_url_lossy().password(),
        Some("fixturepgpasssecret")
    );
    assert_eq!(accepted.get_options(), Some("-c statement_timeout=500ms"));

    // Trust and peer authentication do not need a password. PostgreSQL startup
    // switches and their ordering are independent of credential discovery.
    fs::write(&passfile, "fixture_malformed_passfile\n").unwrap();
    let raw = "options=-fs&options%5Bwork_mem%5D=4MB&options=-c%20TimeZone%3DUTC";
    for credentials in ["probe", "probe:explicit"] {
        let options =
            explicit_connect_options(&format!("postgres://{credentials}@localhost/db?{raw}"))
                .unwrap();
        assert_eq!(
            options.get_options(),
            Some("-fs -c work_mem=4MB -c TimeZone=UTC")
        );
    }

    let rejected = explicit_connect_options(
        "postgres://probe@127.0.0.1:5432/probe?fixture_unknown_key=fixture_query_value&sslmode=invalid",
    );
    assert!(rejected.is_err());

    // An unrelated caller tracing event must still reach the `log` logger when
    // no tracing subscriber was installed (ordinary `tracing/log` mode).
    tracing::warn!("caller_unrelated_warning_marker");

    let captured = logger().records.lock().unwrap().join("\n");
    for secret in [
        "fixture_unknown_key",
        "fixture_query_value",
        "fixture_malformed_passfile",
        "fixturepgpasssecret",
    ] {
        assert!(
            !captured.contains(secret),
            "sensitive marker {secret} leaked to log: {captured}"
        );
    }
    assert!(
        captured.contains("caller_unrelated_warning_marker"),
        "caller tracing event did not reach log logger after explicit_connect_options: {captured}"
    );
}
