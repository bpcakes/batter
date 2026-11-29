//! The operator command against a disposable PostgreSQL 18 database, spawned
//! as a binary over catalogs that real heartbeats published.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#![allow(clippy::expect_used, reason = "a panic fails the test")]

#[path = "live/support.rs"]
mod support;

use serde_json::Value;
use support::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn refused_writes_exit_3_and_write_nothing() {
    let db = Database::seeded().await;
    let refused = |args: &[&str]| {
        let run = db.cli(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
        assert_eq!(run.code, 3, "{run:?}");
        run.json()["data"]["refusal"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        refused(&[
            "set",
            "never_declared",
            "on",
            "--actor",
            "ops",
            "--reason",
            "test",
            "--yes"
        ]),
        "undeclared"
    );
    assert_eq!(
        refused(&[
            "set", "halt", "on", "--actor", "ops", "--reason", "test", "--yes"
        ]),
        "wrong_kind"
    );
    assert_eq!(
        refused(&[
            "kill",
            "fast_path",
            "engage",
            "--actor",
            "ops",
            "--reason",
            "test",
            "--yes"
        ]),
        "wrong_kind"
    );
    assert_eq!(
        refused(&[
            "set", "rollout", "on", "--actor", "ops", "--reason", "test", "--yes"
        ]),
        "coordinated"
    );
    assert_eq!(db.head().await, 0);
    assert_eq!(db.audits().await, 0);

    let accepted = db.cli_args(&[
        "set",
        "rollout",
        "on",
        "--actor",
        "ops",
        "--reason",
        "test",
        "--yes",
        "--accept-rolling-flip",
    ]);
    assert_eq!(accepted.code, 0, "{accepted:?}");
    let accepted = accepted.json();
    assert_eq!(accepted["outcome"], "written");
    // An accepted coordinated flip is named in the outcome and warned about.
    assert_eq!(accepted["data"]["deferral"]["flip"], "coordinated");
    let warnings = accepted["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().starts_with(
                "rollout is declared coordinated: processes apply this write poll by poll"
            )),
        "{warnings:?}"
    );
    let stale = db.cli_args(&[
        "set",
        "fast_path",
        "on",
        "--actor",
        "ops",
        "--reason",
        "test",
        "--if-revision",
        "5/7c283f7b-b368-49a2-9b2d-34bdda935609",
    ]);
    assert_eq!(stale.code, 3);
    assert_eq!(stale.json()["data"]["refusal"], "revision_above_head");
    let unchanged = db.cli_args(&[
        "set",
        "rollout",
        "on",
        "--actor",
        "ops",
        "--reason",
        "test",
        "--if-revision",
        accepted["data"]["write_id"].as_str().unwrap(),
        "--accept-rolling-flip",
    ]);
    assert_eq!(unchanged.code, 0);
    assert_eq!(unchanged.json()["outcome"], "unchanged");
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn releasing_a_switch_a_settings_floor_holds_warns_with_the_count() {
    let db = Database::seeded().await;
    let engaged = db.cli_args(&[
        "kill", "halt", "engage", "--actor", "ops", "--reason", "contain", "--yes",
    ]);
    assert_eq!(engaged.code, 0, "{engaged:?}");
    let released = db.cli_args(&[
        "kill",
        "halt",
        "release",
        "--actor",
        "ops",
        "--reason",
        "recovered",
        "--if-revision",
        engaged.json()["data"]["write_id"].as_str().unwrap(),
    ]);
    assert_eq!(released.code, 0, "{released:?}");
    let warnings = released.json()["warnings"].clone();
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("1 Live processes keep halt engaged"),
        "{warnings}"
    );
    assert_eq!(warnings.as_array().unwrap().len(), 1, "{warnings}");
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn the_read_commands_report_revisions_filters_history_and_the_fleet() {
    let db = Database::seeded().await;
    let show = db.cli_args(&["show", "fast_path"]);
    assert_eq!(show.code, 0);
    assert_eq!(
        show.json()["data"]["revision"],
        0,
        "an absent key is revision 0"
    );
    // A key neither stored nor declared has no kind or value type: null, not
    // an empty string.
    let unknown = db.cli_args(&["show", "never_declared"]);
    assert_eq!(unknown.code, 0, "{unknown:?}");
    let unknown = unknown.json();
    assert_eq!(unknown["data"]["kind"], Value::Null, "{unknown}");
    assert_eq!(unknown["data"]["value_type"], Value::Null, "{unknown}");
    assert_eq!(unknown["data"]["revision"], 0);
    assert_eq!(unknown["data"]["revision_guard"], "0");
    let rolling = db
        .cli_args(&[
            "set",
            "fast_path",
            "on",
            "--actor",
            "ops",
            "--reason",
            "go",
            "--if-revision",
            "0",
        ])
        .json();
    assert_eq!(rolling["data"]["deferral"]["flip"], "rolling");
    assert!(
        !rolling.to_string().contains("declared coordinated"),
        "{rolling}"
    );
    assert_eq!(
        db.cli_args(&["show", "fast_path"]).json()["data"]["revision"],
        1
    );

    let keys = |filter: &str| -> Vec<String> {
        db.cli_args(&["list", filter]).json()["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["key"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(keys("--expired"), ["old_path"]);
    assert_eq!(keys("--orphaned"), ["orphan_path"]);
    assert_eq!(
        keys("--declared-only"),
        ["halt", "old_path", "orphan_path", "rollout"]
    );
    let history = db.cli_args(&["history", "fast_path"]).json();
    assert_eq!(history["data"][0]["actor"], "ops");
    assert_eq!(history["data"][0]["version"], 1);
    // The event carries the audit row's own timestamp, as RFC 3339.
    let recorded =
        chrono::DateTime::parse_from_rfc3339(history["data"][0]["recorded_at"].as_str().unwrap())
            .unwrap();
    let stored: i64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM recorded_at) * 1000000)::bigint FROM flags.flag_audit WHERE version = 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(recorded.timestamp_micros(), stored);

    let fleet = db
        .cli_args(&[
            "fleet",
            "--write",
            history["data"][0]["write_id"].as_str().unwrap(),
        ])
        .json();
    assert_eq!(fleet["data"]["live_groups"].as_array().unwrap().len(), 1);
    assert_eq!(fleet["data"]["live_groups"][0]["processes"], 2);
    assert_eq!(
        fleet["data"]["live_groups"][0]["snapshot_source"],
        "control_plane"
    );
    let declarers = db.cli_args(&["fleet", "--flag", "fast_path"]).json();
    let presence: Vec<&str> = declarers["data"]["declarers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["presence"].as_str().unwrap())
        .collect();
    assert_eq!(presence, ["live", "live", "stopped"]);
    db.close().await;
}

/// The command reads one bounded page: by default the newest, so the event an
/// uncertain write points to is shown however long the history is, with a
/// warning that older events are retained; `--after` walks them forward.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn history_shows_the_newest_page_and_walks_older_events_forward() {
    let db = Database::seeded().await;
    let page = batter_flags_postgres::HISTORY_PAGE;
    db.audited_writes("fast_path", page + 1).await;
    let head = db.head().await;
    let newest = db.cli_args(&["history", "fast_path"]);
    assert_eq!(newest.code, 0, "{newest:?}");
    let newest = newest.json();
    let entries = newest["data"].as_array().unwrap();
    assert_eq!(entries.len(), page);
    assert_eq!(entries.last().unwrap()["version"], head);
    assert_eq!(
        newest["warnings"][0],
        "older events are retained; read them from the start with --after 0"
    );

    let first = db
        .cli_args(&["history", "fast_path", "--after", "0"])
        .json();
    let entries = first["data"].as_array().unwrap();
    assert_eq!(entries.len(), page);
    let last = entries.last().unwrap()["version"].as_u64().unwrap();
    assert_eq!(
        first["warnings"][0],
        format!("more events follow; re-run with --after {last}")
    );
    let rest = db
        .cli_args(&["history", "fast_path", "--after", &last.to_string()])
        .json();
    assert_eq!(rest["data"].as_array().unwrap().len(), 1);
    assert_eq!(rest["data"][0]["version"], head);
    assert!(rest.get("warnings").is_none(), "{rest}");
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn json_output_is_one_document_for_every_exit_but_a_parser_usage_error() {
    let db = Database::seeded().await;
    for (args, code) in [
        (vec!["show", "fast_path"], 0),
        (
            vec![
                "set",
                "never_declared",
                "on",
                "--actor",
                "ops",
                "--reason",
                "x",
                "--yes",
            ],
            3,
        ),
    ] {
        let run = db.cli_args(&args);
        assert_eq!(run.code, code);
        assert_eq!(run.stdout.trim().lines().count(), 1, "{run:?}");
        let _: Value = serde_json::from_str(run.stdout.trim()).unwrap();
    }
    let missing = run_cli(&[], &["--output", "json", "show", "fast_path"]);
    assert_eq!(missing.code, 2);
    assert_eq!(missing.json()["outcome"], "usage");
    let refused = run_cli(
        &[(
            "BATTER_FLAGS_DATABASE_URL",
            "postgres://ops@127.0.0.1:1/flags?sslmode=disable",
        )],
        &["--output", "json", "--timeout", "2", "show", "fast_path"],
    );
    assert_eq!(refused.code, 1);
    assert_eq!(refused.json()["outcome"], "failed");
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn no_sentinel_reaches_either_stream() {
    const SENTINEL: &str = "SENTINEL-7f3a";
    let db = Database::seeded().await;
    let cases: Vec<(String, Vec<&str>)> = vec![
        // Connection refused.
        (
            format!("postgres://ops:{SENTINEL}@127.0.0.1:1/flags?sslmode=disable"),
            vec!["show", "fast_path"],
        ),
        // URL policy refusal.
        (
            format!("postgres://ops:{SENTINEL}@db.example.invalid/flags?sslmode=disable"),
            vec!["show", "fast_path"],
        ),
        // A guard refusal over a live connection, with the sentinel in the reason.
        (
            db.url_with_password(SENTINEL),
            vec![
                "set", "halt", "on", "--actor", "ops", "--reason", SENTINEL, "--yes",
            ],
        ),
    ];
    for (url, args) in cases {
        for output in ["text", "json"] {
            let mut full = vec!["--output", output, "--timeout", "3"];
            full.extend(args.iter().copied());
            let run = run_cli(&[("BATTER_FLAGS_DATABASE_URL", &url)], &full);
            assert!(
                !run.stdout.contains(SENTINEL) && !run.stderr.contains(SENTINEL),
                "{run:?}"
            );
            assert_ne!(run.code, 0);
        }
    }
    db.close().await;
}

#[test]
fn arguments_are_validated_before_any_connection() {
    let unreachable = [(
        "BATTER_FLAGS_DATABASE_URL",
        "postgres://ops@127.0.0.1:1/flags?sslmode=disable",
    )];
    let numeric = run_cli(
        &unreachable,
        &[
            "--output",
            "json",
            "set",
            "fast_path",
            "on",
            "--actor",
            "ops",
            "--reason",
            "test",
            "--if-revision",
            "1",
        ],
    );
    assert_eq!(numeric.code, 2);
    assert!(
        numeric.json()["message"]
            .as_str()
            .unwrap()
            .contains("revision_guard")
    );
    for args in [
        vec![
            "--output",
            "json",
            "set",
            "fast_path",
            "on",
            "--actor",
            "ops",
            "--reason",
            "x",
        ],
        vec![
            "--output",
            "json",
            "set",
            "fast_path",
            "on",
            "--actor",
            "ops",
            "--reason",
            "x",
            "--yes",
            "--if-revision",
            "0",
        ],
        vec!["--output", "json", "show", "Not A Key"],
    ] {
        let run = run_cli(&unreachable, &args);
        assert_eq!(run.code, 2, "{run:?}");
        assert_eq!(run.json()["outcome"], "usage");
    }
}

#[test]
fn a_signal_during_a_stalled_preflight_ends_the_command_at_once() {
    // A server that accepts and never answers holds the preflight open.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "postgres://ops@{}/flags?sslmode=disable",
        listener.local_addr().unwrap()
    );
    let (accepted, connected) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
            if accepted.send(()).is_err() {
                return;
            }
        }
    });
    let read = ["--output", "json", "--timeout", "60", "show", "fast_path"];
    let write = [
        "--output",
        "json",
        "--timeout",
        "60",
        "kill",
        "halt",
        "engage",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ];
    for args in [&read[..], &write[..]] {
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_batter-flags"))
            .env_clear()
            .env("BATTER_FLAGS_DATABASE_URL", &url)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        connected
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the preflight connects");
        let signalled = std::time::Instant::now();
        signal(&child, "-INT");
        let run = finish(child);
        assert!(
            signalled.elapsed() < std::time::Duration::from_secs(20),
            "the signal ended the command, not its 60 s timeout: {run:?}"
        );
        assert_eq!(run.code, 1, "{run:?}");
        assert_eq!(run.json()["outcome"], "interrupted", "{run:?}");
    }
}
