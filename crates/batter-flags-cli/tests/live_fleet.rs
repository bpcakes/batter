//! Fleet reports from the flags command on PostgreSQL 18.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#![allow(clippy::expect_used, reason = "a panic fails the test")]

#[path = "live/support.rs"]
mod support;

use support::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_pruned_declaration_leaves_a_stored_row_but_no_retained_catalog() {
    let db = Database::seeded().await;
    let change = |operation: &[&str]| {
        let mut args = operation.to_vec();
        args.extend(["--actor", "ops", "--reason", "rollout", "--yes"]);
        db.cli_args(&args)
    };
    for operation in [["set", "fast_path", "on"], ["kill", "halt", "engage"]] {
        let first = change(&operation);
        assert_eq!(first.json()["outcome"], "written", "{first:?}");
    }
    db.prune_seeded_declarations().await;
    let unchanged = change(&["set", "fast_path", "on"]);
    assert_eq!(unchanged.json()["outcome"], "unchanged");
    for operation in [["set", "fast_path", "off"], ["kill", "halt", "release"]] {
        let refused = change(&operation);
        assert_eq!(refused.code, 3, "{refused:?}");
        assert_eq!(refused.json()["data"]["refusal"], "undeclared");
        assert!(refused.json().get("warnings").is_none());
    }
    assert_eq!(db.head().await, 2);
    for operation in ["archive", "restore"] {
        let written = change(&[operation, "fast_path"]);
        assert_eq!(written.code, 0, "{written:?}");
        let report = written.json();
        assert_eq!(report["outcome"], "written_undeclared");
        assert_eq!(report["data"]["basis"], "never_declared");
        assert_eq!(
            report["warnings"][0],
            "no retained catalog declares the key. The fleet cannot confirm whether this write was applied"
        );
    }
    assert_eq!(db.audits().await, 4);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn no_live_report_cannot_rule_out_a_previous_or_silent_application() {
    let db = Database::seeded().await;
    let set = |value| {
        db.cli_args(&[
            "set",
            "fast_path",
            value,
            "--actor",
            "ops",
            "--reason",
            "rollout",
            "--yes",
        ])
        .json()
    };
    let written = set("on");
    let write = written["data"]["write_id"].as_str().unwrap();
    sqlx::query(
        "UPDATE flags.flag_processes SET snapshot_version = 1, \
                 publication_id = (SELECT publication_id FROM flags.flag_audit WHERE version = 1) \
                 WHERE stopped_at IS NULL",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let rollout = || db.cli_args(&["fleet", "--write", write]).json();
    assert_eq!(rollout()["data"]["rollout"]["reached"], true);
    sqlx::query("UPDATE flags.flag_processes SET stopped_at = clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    let stopped = rollout();
    assert_eq!(
        stopped["message"],
        "no process is Live to confirm rollout of version 1"
    );
    assert_eq!(
        stopped["data"]["rollout"],
        serde_json::json!({"reached":false, "live":0})
    );
    assert!(
        stopped["data"]["not_live"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["state"] == "stopped" && row["snapshot_version"] == 1)
    );

    db.silent("silent").await;
    let next = set("off");
    assert_eq!(next["outcome"], "written_undeclared");
    assert_eq!(next["data"]["basis"], "no_live_declarer");
    assert_eq!(next["data"]["version"], 2);
    assert!(next["data"]["write_id"].as_str().unwrap().starts_with("2/"));
    assert_eq!(
        next["warnings"][0],
        "no Live process declares the key (no_live_declarer). The fleet cannot confirm whether this write was applied"
    );
    assert!(
        rollout()["data"]["not_live"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["state"] == "silent")
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_restored_file_version_is_grouped_apart_from_an_applied_one() {
    let db = Database::seeded().await;
    let set = |value| {
        db.cli_args(&[
            "set",
            "fast_path",
            value,
            "--actor",
            "ops",
            "--reason",
            "rollout",
            "--yes",
        ])
    };
    let written = set("on");
    assert_eq!(written.code, 0, "{written:?}");
    let written = written.json();
    let write_id = written["data"]["write_id"].as_str().unwrap();
    let absent = db
        .cli_args(&["fleet", "--write", "1/00000000-0000-0000-0000-000000000000"])
        .json();
    assert_eq!(
        absent["data"]["rollout"],
        serde_json::json!({"reached": false, "write_absent": true})
    );
    let fleet = db.cli_args(&["fleet", "--write", write_id]).json();
    assert_eq!(
        fleet["data"]["live_groups"][0]["snapshot_source"],
        "control_plane"
    );
    sqlx::query(
        "UPDATE flags.flag_processes SET snapshot_source = 'persisted_file', snapshot_version = 1 WHERE process_id = (SELECT process_id FROM flags.flag_processes WHERE stopped_at IS NULL ORDER BY process_id LIMIT 1)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE flags.flag_processes SET snapshot_version = 1, publication_id = (SELECT publication_id FROM flags.flag_audit WHERE version = 1) WHERE stopped_at IS NULL AND snapshot_source = 'control_plane'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let split = db.cli_args(&["fleet", "--write", write_id]).json();
    let mut sources: Vec<(String, u64)> = split["data"]["live_groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            assert_eq!(group["snapshot_version"], 1, "{split}");
            (
                group["snapshot_source"].as_str().unwrap().to_owned(),
                group["processes"].as_u64().unwrap(),
            )
        })
        .collect();
    sources.sort();
    assert_eq!(
        sources,
        [
            ("control_plane".to_owned(), 1),
            ("persisted_file".to_owned(), 1)
        ],
        "{split}"
    );
    assert_eq!(split["data"]["rollout"]["reached"], false, "{split}");
    assert_eq!(split["data"]["rollout"]["applied"], 1, "{split}");
    assert!(
        split["message"]
            .as_str()
            .unwrap()
            .contains("at or above version 1")
    );
    assert_eq!(
        split["data"]["rollout"]["behind"].as_array().unwrap().len(),
        1,
        "{split}"
    );
    assert_eq!(
        fleet["data"]["not_live"].as_array().unwrap().len(),
        1,
        "the stopped process stands apart"
    );
    assert_eq!(fleet["data"]["rollout"]["reached"], false);
    let changed = set("off");
    assert_eq!(changed.json()["data"]["version"], 2, "{changed:?}");
    sqlx::query(
        "UPDATE flags.flag_processes SET snapshot_source = 'control_plane', snapshot_version = 2,
         publication_id = (SELECT publication_id FROM flags.flag_audit WHERE version = 2)
         WHERE stopped_at IS NULL",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let later = db.cli_args(&["fleet", "--write", write_id]).json();
    assert_eq!(later["data"]["rollout"]["reached"], true, "{later}");
    assert_eq!(
        later["message"],
        "all 2 Live processes report a confirmed publication at or above version 1"
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn an_overflowing_floor_sample_is_reported_as_unknown_not_engaged() {
    let db = Database::seeded().await;
    db.live(&["fast_path", "halt"], "build-overflow").await;
    db.live(&["fast_path"], "build-undeclaring").await;
    sqlx::query(
        "UPDATE flags.flag_processes SET floor_overflow = 2 WHERE build IN ('build-overflow', 'build-undeclaring')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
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
    let warnings: Vec<String> = released.json()["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].starts_with("1 Live processes keep halt engaged"),
        "{warnings:?}"
    );
    assert!(
        warnings[1]
            .starts_with("1 Live processes declaring halt report more floor-engaged switches")
            && warnings[1].ends_with("is unknown"),
        "{warnings:?}"
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn releasing_an_already_released_switch_still_warns_about_floors() {
    let db = Database::seeded().await;
    let release = || {
        db.cli_args(&[
            "kill",
            "halt",
            "release",
            "--actor",
            "ops",
            "--reason",
            "recovered",
            "--yes",
        ])
    };
    let first = release();
    assert_eq!(first.code, 0, "{first:?}");
    assert_eq!(first.json()["outcome"], "written");
    let again = release();
    assert_eq!(again.code, 0, "{again:?}");
    let again = again.json();
    assert_eq!(again["outcome"], "unchanged", "{again}");
    let warnings = again["warnings"].as_array().expect("a floor warning");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("1 Live processes keep halt engaged"),
        "{warnings:?}"
    );
    db.close().await;
}
