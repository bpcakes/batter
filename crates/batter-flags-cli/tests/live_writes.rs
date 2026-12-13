//! Write outcomes, signals and archival through the flags command.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#![allow(clippy::expect_used, reason = "a panic fails the test")]

#[path = "live/support.rs"]
mod support;

use support::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn unjudged_catalogs_report_what_the_writer_could_not_decode() {
    let db = Database::seeded().await;
    db.seed_unjudged_catalogs().await;
    let mut args = vec![
        "set",
        "governed_0",
        "on",
        "--actor",
        "ops",
        "--reason",
        "rollout",
        "--yes",
    ];
    let refused = db.cli_args(&args);
    assert_eq!(refused.code, 3, "{refused:?}");
    let refusal = refused.json();
    assert_eq!(refusal["data"]["refusal"], "invariants_unjudged");
    let counts = serde_json::json!({"catalogs": 2, "undecodable": 1, "held_governors": 1});
    for key in ["catalogs", "undecodable", "held_governors"] {
        assert_eq!(refusal["data"][key], counts[key]);
    }
    let warning = "this writer could not check all invariants for Live or Silent declarers. It could not decode 1 manifest. In 1 catalog, more than four governing switches have rows this writer cannot decode.";
    assert!(
        refusal["message"].as_str().unwrap().contains(warning),
        "{refusal}"
    );
    let text = finish(db.spawn(&args));
    assert_eq!(text.code, 3, "{text:?}");
    assert!(text.stderr.contains(warning), "{text:?}");
    assert_eq!(db.head().await, 5);

    args.push("--accept-invariant-hold");
    let written = db.cli_args(&args);
    assert_eq!(written.code, 0, "{written:?}");
    let report = written.json();
    assert_eq!(report["data"]["deferral"]["unjudged"], counts);
    assert_eq!(report["warnings"][0], warning);
    let direct = db.cli_args(&[
        "kill", "halt_a", "release", "--actor", "ops", "--reason", "resume", "--yes",
    ]);
    assert_eq!(direct.code, 3, "{direct:?}");
    assert_eq!(direct.json()["data"]["refusal"], "unknown_row_encoding");
    assert_eq!(
        direct.json()["message"],
        "nothing written: this writer cannot decode the stored row"
    );
    assert_eq!(db.head().await, 6);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_held_governor_may_override_a_flag_or_hold_its_dependent() {
    let db = Database::seeded().await;
    db.live(&["governed_by_pause"], "worker").await;
    db.live(&["governed", "pause"], "independent").await;
    let released = db.cli_args(&[
        "kill", "pause", "release", "--actor", "ops", "--reason", "resume", "--yes",
    ]);
    assert_eq!(released.json()["data"]["version"], 1, "{released:?}");
    sqlx::raw_sql(
        r#"
        BEGIN;
        SELECT set_config('batter_flags.actor','fixture',true),
               set_config('batter_flags.reason','newer encoding',true),
               set_config('batter_flags.guard','unconditional',true);
        UPDATE flags.flag_control SET version = 2;
        UPDATE flags.flag_state SET state = '{"encoding":2,"switch":"engaged"}',
            updated_version = 2 WHERE name = 'pause';
        UPDATE flags.flag_processes SET held_keys = ARRAY['pause'], snapshot_version = 2
            WHERE build = 'worker';
        COMMIT;
    "#,
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let written = db.cli_args(&[
        "set", "governed", "on", "--actor", "ops", "--reason", "rollout", "--yes",
    ]);
    assert_eq!(written.code, 0, "{written:?}");
    let report = written.json();
    assert_eq!(report["data"]["live_declaring"], 2);
    assert_eq!(
        report["data"]["deferral"]["overridden_by"],
        serde_json::json!(["pause"])
    );
    assert_eq!(
        report["warnings"][0],
        "pause may override governed. The code default applies when the build declares this relationship and pause is engaged"
    );
    // A worker retaining Released satisfies the requirement. Only Engaged holds the dependent.
    let mut args = vec![
        "set", "summary", "on", "--actor", "ops", "--reason", "rollout", "--yes",
    ];
    let refused = db.cli_args(&args);
    assert_eq!(refused.code, 3, "{refused:?}");
    let refusal = refused.json();
    assert_eq!(refusal["data"]["refusal"], "invariant_unmet");
    let possible =
        "summary may be held at its declared base because summary on requires governed on";
    assert!(
        refusal["message"].as_str().unwrap().contains(possible),
        "{refusal}"
    );
    let text = finish(db.spawn(&args));
    assert_eq!(text.code, 3, "{text:?}");
    assert!(text.stderr.contains(possible), "{text:?}");
    assert_eq!(db.head().await, 3);

    args.push("--accept-invariant-hold");
    let accepted = db.cli_args(&args);
    assert_eq!(accepted.code, 0, "{accepted:?}");
    let report = accepted.json();
    let deferral = &report["data"]["deferral"];
    assert_eq!(deferral["overridden_by"], serde_json::json!([]));
    assert_eq!(deferral["unmet"], refusal["data"]["unmet"]);
    assert_eq!(deferral["unmet"][0]["held"], "summary");
    assert_eq!(deferral["unmet"][0]["basis"], "code_default");
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with(possible),
        "{report}"
    );
    assert_eq!(db.head().await, 4);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn an_interrupt_before_commit_rolls_back_and_one_during_commit_is_deferred() {
    let db = Database::seeded().await;
    let mut holder = db.pool.begin().await.unwrap();
    sqlx::query("SELECT version FROM flags.flag_control FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let child = db.spawn(&[
        "--output",
        "json",
        "--timeout",
        "20",
        "kill",
        "halt",
        "engage",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    db.wait_for_lock_wait().await;
    signal(&child, "-INT");
    let run = finish(child);
    holder.rollback().await.unwrap();
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(run.json()["outcome"], "interrupted", "{run:?}");
    assert_eq!(db.audits().await, 0);

    db.slow_commit(2).await;
    let child = db.spawn(&[
        "--output",
        "json",
        "--timeout",
        "20",
        "kill",
        "halt",
        "release",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    db.wait_for_sleep().await;
    signal(&child, "-INT");
    let run = finish(child);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.json()["outcome"], "written");
    assert!(
        run.json()["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("fleet read interrupted"))
    );
    assert_eq!(db.audits().await, 1);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn sigterm_during_the_floor_read_returns_the_settled_release() {
    let db = Database::seeded().await;
    db.slow_commit(2).await;
    let child = db.spawn(&[
        "--output",
        "json",
        "--timeout",
        "20",
        "kill",
        "halt",
        "release",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    db.wait_for_sleep().await;
    // Queue behind the write's lock. The floor read then waits behind us.
    let mut holder = db.pool.begin().await.unwrap();
    sqlx::query("LOCK flags.flag_processes IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    db.wait_for_lock_wait().await;
    signal(&child, "-TERM");
    let run = finish(child);
    holder.rollback().await.unwrap();
    let report = run.json();
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(report["outcome"], "written");
    assert!(report["data"]["write_id"].is_string());
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("fleet read interrupted")
    );
    assert_eq!(db.audits().await, 1);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_commit_the_database_rejects_exits_1_with_nothing_written() {
    let db = Database::seeded().await;
    db.failing_commit().await;
    let run = db.cli_args(&[
        "kill", "halt", "engage", "--actor", "ops", "--reason", "x", "--yes",
    ]);
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(run.json()["data"]["sqlstate"], "P0001");
    assert!(
        run.json()["message"]
            .as_str()
            .unwrap()
            .contains("nothing written")
    );
    assert_eq!(db.audits().await, 0);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_lost_commit_acknowledgement_exits_4_with_re_run_guidance() {
    let db = Database::seeded().await;
    db.lost_commit().await;
    let run = db.cli_args(&[
        "kill", "halt", "engage", "--actor", "ops", "--reason", "x", "--yes",
    ]);
    assert_eq!(run.code, 4, "{run:?}");
    assert_eq!(run.stdout.trim().lines().count(), 1);
    let report = run.json();
    assert_eq!(report["outcome"], "uncertain");
    assert!(
        report["message"]
            .as_str()
            .unwrap()
            .contains("--if-revision")
    );
    let proposed: batter_flags_postgres::WriteId = report["data"]["proposed_write_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(report["data"]["proposed_version"], proposed.version().get());
    assert!(
        report["message"]
            .as_str()
            .unwrap()
            .contains(&proposed.to_string())
    );
    // Only the test peer knows COMMIT rolled back. The client must reconcile through history.
    assert_eq!(db.audits().await, 0);
    sqlx::query("DROP TRIGGER lose_commit ON flags.flag_audit")
        .execute(&db.pool)
        .await
        .unwrap();
    let replacement = db
        .cli_args(&[
            "kill", "halt", "engage", "--actor", "ops", "--reason", "x", "--yes",
        ])
        .json();
    assert_eq!(replacement["data"]["version"], proposed.version().get());
    assert_ne!(replacement["data"]["write_id"], proposed.to_string());
    let fleet = db
        .cli_args(&["fleet", "--write", &proposed.to_string()])
        .json();
    assert_eq!(fleet["data"]["rollout"]["write_absent"], true);

    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn archive_and_restore_follow_the_declaration_gate_and_a_stop_clears_a_silent_block() {
    let db = Database::seeded().await;
    db.cli_args(&[
        "set",
        "fast_path",
        "on",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    let archived = db.cli_args(&[
        "archive",
        "fast_path",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    assert_eq!(archived.code, 3, "{archived:?}");
    assert_eq!(archived.json()["data"]["refusal"], "still_declared");
    let restored = db.cli_args(&[
        "restore",
        "fast_path",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    assert_eq!(restored.code, 0);
    assert_eq!(restored.json()["outcome"], "unchanged");

    sqlx::query("UPDATE flags.flag_processes SET stopped_at = clock_timestamp()")
        .execute(&db.pool)
        .await
        .unwrap();
    let silent = db.silent("build-silent").await;
    sqlx::query("UPDATE flags.flag_catalog_entries SET kind = 'mode' WHERE key = 'fast_path'")
        .execute(&db.pool)
        .await
        .unwrap();
    let request = [
        "set",
        "fast_path",
        "off",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ];
    let blocked = db.cli_args(&request);
    assert_eq!(blocked.code, 3, "{blocked:?}");
    let report = blocked.json();
    assert_eq!(report["data"]["refusal"], "undecodable_by_live_declaration");
    assert_eq!(report["data"]["builds"][0]["presence"], "silent");
    let message = report["message"].as_str().unwrap();
    for hint in ["fleet --flag fast_path", "stop", "prune", "eligible"] {
        assert!(message.contains(hint), "{message}");
    }
    silent.stop(deadline()).await.unwrap();
    let written = db.cli_args(&request);
    assert_eq!(written.code, 0, "{written:?}");
    assert_eq!(written.json()["outcome"], "written_undeclared");
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_write_leaving_an_invariant_unmet_is_refused_until_the_hold_is_accepted() {
    let db = Database::seeded().await;
    db.live(&["ledger"], "build-ledger").await;
    let set = |key: &str, extra: &[&str]| {
        let mut args = vec![
            "set", key, "on", "--actor", "ops", "--reason", "test", "--yes",
        ];
        args.extend_from_slice(extra);
        db.cli_args(&args)
    };
    let head = db.head().await;
    let refused = set("ledger_v2", &[]);
    assert_eq!(refused.code, 3, "{refused:?}");
    let report = refused.json();
    assert_eq!(report["data"]["refusal"], "invariant_unmet");
    let unmet = &report["data"]["unmet"][0];
    assert_eq!(
        (
            &unmet["held"],
            &unmet["rule"],
            &unmet["flag"],
            &unmet["other"],
            &unmet["basis"]
        ),
        (
            &"ledger_v2".into(),
            &"requires".into(),
            &"ledger_v2".into(),
            &"ledger_audit".into(),
            &"code_default".into()
        )
    );
    assert!(
        report["message"]
            .as_str()
            .unwrap()
            .contains("--accept-invariant-hold"),
        "{report}"
    );
    assert_eq!(db.head().await, head, "nothing was written");

    let accepted = set("ledger_v2", &["--accept-invariant-hold"]);
    assert_eq!(accepted.code, 0, "{accepted:?}");
    let report = accepted.json();
    assert_eq!(report["outcome"], "written");
    assert_eq!(report["data"]["deferral"]["unmet"][0]["flag"], "ledger_v2");
    assert!(
        report["warnings"][0].as_str().unwrap().starts_with(
            "ledger_v2 may be held at its declared base because ledger_v2 on requires ledger_audit on"
        ),
        "{report}"
    );

    let cascade = set("stage_three", &[]);
    assert_eq!(cascade.code, 3, "{cascade:?}");
    let refusal = cascade.json();
    assert_eq!(refusal["data"]["unmet"][0]["basis"], "code_default");
    let explanation = "stage_three on requires ledger_v2 on (judged against a code default)";
    assert!(refusal["message"].as_str().unwrap().contains(explanation));
    let accepted = set("stage_three", &["--accept-invariant-hold"]);
    assert_eq!(accepted.code, 0, "{accepted:?}");
    let accepted = accepted.json();
    assert_eq!(
        accepted["data"]["deferral"]["unmet"],
        refusal["data"]["unmet"]
    );
    assert!(
        accepted["warnings"][0]
            .as_str()
            .unwrap()
            .contains(explanation)
    );

    let met = set("ledger_audit", &[]);
    assert_eq!(met.code, 0, "{met:?}");
    assert_eq!(
        met.json()["data"]["deferral"]["unmet"],
        serde_json::json!([])
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_toggle_variant_other_than_on_or_off_is_refused() {
    let db = Database::seeded().await;
    let run = db.cli_args(&[
        "set",
        "fast_path",
        "maybe",
        "--actor",
        "ops",
        "--reason",
        "x",
        "--yes",
    ]);
    assert_eq!(run.code, 3, "{run:?}");
    assert_eq!(run.json()["data"]["refusal"], "not_a_toggle_variant");
    assert_eq!(db.head().await, 0);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn guard_from_another_history_at_the_same_version_refuses_the_write() {
    let original = Database::seeded().await;
    let restored = Database::seeded().await;
    let set = |db: &Database, variant: &str, guard: &str| {
        db.cli_args(&[
            "set",
            "fast_path",
            variant,
            "--actor",
            "ops",
            "--reason",
            "change",
            "--if-revision",
            guard,
        ])
    };
    assert_eq!(set(&original, "off", "0").code, 0);
    assert_eq!(set(&restored, "on", "0").code, 0);
    let show = |db: &Database| db.cli_args(&["show", "fast_path"]).json()["data"].clone();
    let from_original = show(&original);
    let from_restored = show(&restored);
    assert_eq!(from_original["revision"], from_restored["revision"]);
    let old_guard = from_original["revision_guard"].as_str().unwrap();
    let current_guard = from_restored["revision_guard"].as_str().unwrap();
    assert_ne!(old_guard, current_guard);
    let refused = set(&restored, "off", old_guard);
    assert_eq!(refused.code, 3, "{refused:?}");
    assert_eq!(
        refused.json()["data"]["refusal"],
        "revision_history_mismatch"
    );
    assert_eq!(show(&restored), from_restored);
    assert_eq!(restored.audits().await, 1);
    assert_eq!(set(&restored, "off", current_guard).code, 0);
    assert_eq!(restored.audits().await, 2);
    original.close().await;
    restored.close().await;
}
