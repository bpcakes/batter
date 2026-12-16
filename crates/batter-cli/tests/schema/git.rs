use super::{fixture, ok, run, write};
use batter_migrations::{Catalog, Direction};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .expect("start git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 git output")
}

#[test]
fn git_labels_track_commits_dirty_ignored_inputs_non_sql_bundle_files_and_dir_flag() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join(".gitignore"),
        "target/\npg.json\nquery.sql\nobjects/*.ignored\nmigrations/history/\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
    let first_head = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
    let first_short = &first_head[..10];

    let refreshed = ok(root, &["refresh"]);
    assert!(
        refreshed.starts_with(&format!("tea@{first_short} • ")),
        "clean git commit label: {refreshed}"
    );

    let outside = tempfile::tempdir().unwrap();
    let via_dir = ok(outside.path(), &["--dir", root.to_str().unwrap(), "status"]);
    assert!(
        via_dir.starts_with(&format!("tea@{first_short} • ")),
        "--dir works outside the project directory: {via_dir}"
    );

    fs::write(root.join("migrations/README.md"), "notes").unwrap();
    fs::create_dir(root.join("migrations/history")).unwrap();
    fs::write(root.join("migrations/history/.DS_Store"), "finder").unwrap();
    fs::write(root.join("migrations/history/.gitkeep"), "").unwrap();
    let with_ignored_metadata = ok(root, &["status"]);
    assert!(
        with_ignored_metadata.starts_with(&format!("tea@{first_short} • ")),
        "ignored metadata in catalog or ignored history/ must not mark dirty: {with_ignored_metadata}"
    );
    fs::remove_file(root.join("migrations/README.md")).unwrap();
    fs::remove_dir_all(root.join("migrations/history")).unwrap();

    fs::write(root.join("notes.txt"), "unrelated").unwrap();
    git(root, &["add", "notes.txt"]);
    git(root, &["commit", "-qm", "unrelated"]);
    let second_head = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
    let second_short = &second_head[..10];
    let reused = ok(root, &["status"]);
    assert!(
        reused.starts_with(&format!("tea@{second_short} • ")),
        "unrelated commit reuses index with current HEAD label: {reused}"
    );

    fs::write(root.join("objects/local.ignored"), "ignored input").unwrap();
    let dirty_ignored = ok(root, &["refresh"]);
    assert!(
        dirty_ignored.starts_with(&format!("tea@{second_short}+dirty-")),
        "gitignored file inside hashed directory marks revision dirty: {dirty_ignored}"
    );
    fs::remove_file(root.join("objects/local.ignored")).unwrap();

    let restored = ok(root, &["refresh"]);
    assert!(
        restored.starts_with(&format!("tea@{second_short} • ")),
        "removing ignored input returns to clean label: {restored}"
    );

    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    let group_mode_only = ok(root, &["status"]);
    assert!(
        group_mode_only.starts_with(&format!("tea@{second_short} • ")),
        "0755 -> 0700 keeps index valid and commit label clean: {group_mode_only}"
    );

    fs::write(root.join("runner.rs"), "modified").unwrap();
    let dirty_tracked = ok(root, &["refresh"]);
    assert!(
        dirty_tracked.starts_with(&format!("tea@{second_short}+dirty-")),
        "modified tracked input marks revision dirty: {dirty_tracked}"
    );
}

#[test]
fn git_labels_mark_modified_and_untracked_migration_sql_dirty() {
    let temp = fixture();
    let root = temp.path();
    fs::write(root.join(".gitignore"), "target/\npg.json\nquery.sql\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    let clean = format!("tea@{} • ", &head[..10]);
    let dirty = format!("tea@{}+dirty-", &head[..10]);
    let committed = ok(root, &["refresh"]);
    assert!(committed.starts_with(&clean), "clean label: {committed}");

    fs::write(root.join("migrations/1_init.sql"), "SELECT 2;").unwrap();
    record_ledger(root);
    let modified = ok(root, &["refresh"]);
    assert!(
        modified.starts_with(&dirty),
        "modified tracked migration marks revision dirty: {modified}"
    );

    git(root, &["checkout", "--", "migrations/1_init.sql"]);
    fs::write(root.join("migrations/2_next.sql"), "SELECT 3;").unwrap();
    record_ledger(root);
    let untracked = ok(root, &["refresh"]);
    assert!(
        untracked.starts_with(&dirty),
        "untracked migration marks revision dirty: {untracked}"
    );

    fs::remove_file(root.join("migrations/2_next.sql")).unwrap();
    record_ledger(root);
    let restored = ok(root, &["refresh"]);
    assert!(
        restored.starts_with(&clean),
        "reverted migrations return to clean label: {restored}"
    );
}

fn record_ledger(root: &Path) {
    let catalog = Catalog::load(root.join("migrations")).expect("open catalog");
    let rows: Vec<_> = [1, 2]
        .into_iter()
        .filter_map(|version| catalog.get(version, Direction::Up).map(|file| (version, file)))
        .map(|(version, file)| json!({"version": version, "checksum": file.checksum(), "success": true}))
        .collect();
    let path = root.join("pg.json");
    let mut snapshot: Value =
        serde_json::from_slice(&fs::read(&path).expect("read snapshot")).expect("snapshot JSON");
    snapshot["ledgers"]["public._sqlx_migrations"] = json!(rows);
    write(&path, &snapshot);
}

#[test]
fn offline_status_falls_back_to_worktree_label_when_git_is_unavailable() {
    let temp = fixture();
    let root = temp.path();
    run(root, &["refresh"]).unwrap();
    let empty_bin = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_batter"))
        .current_dir(root)
        .env("PATH", empty_bin.path())
        .args(["schema", "status"])
        .output()
        .expect("run batter schema without git");
    assert!(
        output.status.success(),
        "status without git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    assert!(
        stdout.starts_with("tea@worktree-"),
        "missing git falls back to worktree label: {stdout}"
    );
}

fn commit_with_vendored_submodule(root: &Path, list: &str, input: &str, files: &[(&str, &str)]) {
    let sub = tempfile::tempdir().expect("create submodule source");
    for (name, contents) in files {
        fs::write(sub.path().join(name), contents).expect("write submodule file");
    }
    git(sub.path(), &["init", "-q"]);
    git(sub.path(), &["add", "."]);
    git(sub.path(), &["commit", "-qm", "sub"]);

    fs::write(root.join(".gitignore"), "target/\npg.json\nquery.sql\n").expect("write gitignore");
    let config_file = root.join("batter.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&config_file).expect("read config")).expect("config JSON");
    config
        .pointer_mut(list)
        .and_then(Value::as_array_mut)
        .expect("configured path list")
        .push(json!(input));
    write(&config_file, &config);

    git(root, &["init", "-q"]);
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub.path().to_str().expect("UTF-8 submodule path"),
            "vendor/db",
        ],
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
}

#[test]
fn git_labels_fall_back_to_worktree_for_inputs_inside_submodule() {
    let temp = fixture();
    let root = temp.path();
    commit_with_vendored_submodule(
        root,
        "/schema/inputs",
        "vendor/db/setup.sql",
        &[("setup.sql", "SELECT 1;")],
    );

    let clean = ok(root, &["refresh"]);
    assert!(
        clean.starts_with("tea@worktree-"),
        "submodule input must not claim clean parent commit: {clean}"
    );

    fs::write(root.join("vendor/db/setup.sql"), "SELECT 2;").unwrap();
    assert!(
        run(root, &["status"]).unwrap_err().contains("stale"),
        "editing submodule input invalidates cached index"
    );
    let edited = ok(root, &["refresh"]);
    assert!(
        edited.starts_with("tea@worktree-") && edited != clean,
        "dirty submodule input gets updated worktree digest: {edited}"
    );
}

#[test]
fn git_labels_fall_back_to_worktree_for_directories_containing_submodule() {
    for list in [
        "/schema/inputs",
        "/schema/dependencies",
        "/schema/managed/public/triggers",
    ] {
        let temp = fixture();
        let root = temp.path();
        commit_with_vendored_submodule(
            root,
            list,
            "vendor",
            &[("setup.sql", "SELECT 1;"), (".gitignore", "build/\n")],
        );

        let clean = ok(root, &["refresh"]);
        assert!(
            clean.starts_with("tea@worktree-"),
            "{list} directory containing a submodule must not claim clean parent commit: {clean}"
        );

        fs::create_dir(root.join("vendor/db/build")).unwrap();
        fs::write(root.join("vendor/db/build/generated.sql"), "SELECT 2;").unwrap();
        assert_eq!(
            git(
                root,
                &["status", "--porcelain", "--ignored", "--", "vendor"]
            ),
            "",
            "the parent status cannot see files the submodule ignores"
        );
        assert!(
            run(root, &["status"]).unwrap_err().contains("stale"),
            "ignored submodule file in {list} invalidates cached index"
        );
        let edited = ok(root, &["refresh"]);
        assert!(
            edited.starts_with("tea@worktree-") && edited != clean,
            "hidden submodule change in {list} gets updated worktree digest: {edited}"
        );
    }
}

#[test]
fn git_metadata_of_nested_clone_is_not_a_schema_input() {
    let temp = fixture();
    let root = temp.path();
    let clone = root.join("vendor/db");
    fs::create_dir_all(&clone).unwrap();
    fs::write(clone.join("setup.sql"), "SELECT 1;").unwrap();
    git(&clone, &["init", "-q"]);
    git(&clone, &["add", "."]);
    git(&clone, &["commit", "-qm", "nested"]);

    fs::write(root.join(".gitignore"), "target/\npg.json\nquery.sql\n").unwrap();
    let config_file = root.join("batter.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_file).unwrap()).unwrap();
    config["schema"]["inputs"]
        .as_array_mut()
        .unwrap()
        .push(json!("vendor"));
    write(&config_file, &config);
    git(root, &["init", "-q"]);
    git(root, &["-c", "advice.addEmbeddedRepo=false", "add", "."]);
    git(root, &["commit", "-qm", "initial"]);
    let fifo = Command::new("mkfifo")
        .arg(clone.join(".git/fsmonitor--daemon.ipc"))
        .status()
        .unwrap();
    assert!(
        fifo.success(),
        "create a special file under the nested .git"
    );

    let clean = ok(root, &["refresh"]);
    assert!(
        clean.starts_with("tea@worktree-"),
        "directory containing a nested clone must not claim clean parent commit: {clean}"
    );

    git(
        &clone,
        &["commit", "-q", "--allow-empty", "-m", "metadata only"],
    );
    let after_metadata = run(root, &["status"]);
    assert!(
        after_metadata.is_ok(),
        "nested repository metadata is not a schema input: {after_metadata:?}"
    );

    fs::write(clone.join("setup.sql"), "SELECT 2;").unwrap();
    assert!(
        run(root, &["status"]).unwrap_err().contains("stale"),
        "editing a file in the nested clone invalidates cached index"
    );
}
