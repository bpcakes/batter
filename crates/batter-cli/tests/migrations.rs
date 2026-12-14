//! End-to-end Git release, packing, and inspection tests.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::{TempDir, tempdir};

#[path = "migrations/git_source.rs"]
mod git_source;
#[path = "migrations/verification.rs"]
mod verification;

fn checked(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("command output is UTF-8")
}

fn git(root: &Path, args: &[&str]) -> String {
    checked(
        Command::new("git")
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
            .expect("start git"),
    )
}

fn commit(root: &Path) {
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "test"]);
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_batter"))
        .current_dir(root)
        .arg("migrations")
        .args(args)
        .output()
        .expect("start batter")
}

fn repo() -> TempDir {
    let dir = tempdir().expect("create fixture checkout");
    let root = dir.path();
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("migrations")).expect("create migration directory");
    fs::write(
        root.join("migrations/10_a.up.sql"),
        "-- no-transaction\r\nselect 'a';",
    )
    .expect("write up");
    fs::write(root.join("migrations/10_a.down.sql"), "select 'b';").expect("write down");
    commit(root);
    git(root, &["tag", "published"]);
    fs::write(root.join("migrations/2_late.sql"), "select 'late';").expect("write late migration");
    checked(run(root, &["init"]));
    commit(root);
    dir
}

#[test]
fn keeps_release_membership_and_nested_history() {
    let dir = repo();
    let root = dir.path();
    checked(run(root, &["pack", "--revision", "published"]));
    checked(run(root, &["verify", "--base", "HEAD"]));
    assert!(
        root.join("migrations/2_late.sql").is_file(),
        "late file stays loose"
    );
    assert!(
        !root.join("migrations/10_a.up.sql").exists(),
        "released SQL was packed"
    );
    assert_eq!(
        checked(run(root, &["show", "10", "--up"])),
        "-- no-transaction\r\nselect 'a';",
        "verbatim up"
    );
    assert_eq!(
        checked(run(root, &["show", "10", "--down"])),
        "select 'b';",
        "verbatim down"
    );
    assert!(
        !run(root, &["show", "2", "--down"]).status.success(),
        "missing rollback"
    );
    assert!(
        !run(root, &["show", "10", "--up", "--down"])
            .status
            .success(),
        "ambiguous request"
    );
    commit(root);
    let clash = root.join("migrations/10_conflict.sql");
    fs::write(&clash, "SELECT 1;").unwrap();
    assert!(
        !run(root, &["list"]).status.success(),
        "collision with history"
    );
    let packed = checked(run(root, &["list", "--archived"]));
    assert_eq!(
        packed, "10_a.up.sql\n10_a.down.sql\n",
        "allocator sees original names"
    );
    assert_eq!(
        packed,
        checked(run(root, &["list", "--archived", "--at", "HEAD"])),
        "committed history"
    );
    fs::remove_file(clash).unwrap();
    let list = checked(run(root, &["list", "--at", "HEAD", "--json"]));
    let index: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(index["files"][0]["version"], 2, "sort by version");
    assert_eq!(index["files"][2]["direction"], "down", "preserve direction");
    assert_eq!(
        index["packs"][0]["files"], 2,
        "both released files in first pack"
    );
    assert_eq!(
        index["files"][2]["pack"], index["packs"][0]["sha256"],
        "record membership"
    );
    assert_eq!(
        checked(run(root, &["list", "--at", "published"])),
        "10_a.up.sql\n10_a.down.sql\n",
        "inspect old loose history"
    );
    checked(run(root, &["pack", "--revision", "HEAD"]));
    checked(run(root, &["verify", "--base", "HEAD"]));
    checked(run(root, &["export", "flat"]));
    assert_eq!(
        fs::read(root.join("flat/2_late.sql")).unwrap(),
        b"select 'late';",
        "second pack exported"
    );
    assert_eq!(
        fs::read_dir(root.join("migrations/history"))
            .unwrap()
            .count(),
        2,
        "append-only packs"
    );
    assert!(
        !run(root, &["export", "flat"]).status.success(),
        "never overwrite exports"
    );
}

#[test]
fn packing_is_restricted_to_clean_and_lossless_changes() {
    let dir = repo();
    let root = dir.path();
    let file = root.join("migrations/10_a.up.sql");
    fs::write(&file, "select 'EDITED';").unwrap();
    assert!(
        !run(root, &["pack", "--revision", "published"])
            .status
            .success(),
        "dirty files"
    );
    assert!(
        !run(root, &["verify", "--base", "HEAD"]).status.success(),
        "refuse changes"
    );
    commit(root);
    assert!(
        !run(root, &["pack", "--revision", "published"])
            .status
            .success(),
        "edited release"
    );
    assert!(
        !root.join("migrations/history").exists(),
        "no partial archive"
    );
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        "select 'EDITED';",
        "preserve local edits"
    );
}

#[test]
fn pack_inside_the_bundle_stages_outside_it() {
    let repo = repo();
    let root = repo.path().join("migrations");
    checked(run(
        &root,
        &["pack", "--dir", ".", "--revision", "published"],
    ));
    checked(run(&root, &["verify", "--dir", ".", "--base", "HEAD"]));
    assert_eq!(
        checked(run(&root, &["list", "--dir", "."])),
        "2_late.sql\n10_a.up.sql\n10_a.down.sql\n",
        "the whole catalog survives"
    );
    assert!(
        fs::read_dir(repo.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".batter-")),
        "no staging or recovery directories after success"
    );
}

#[test]
fn search_matches_both_archived_directions_and_respects_the_limit() {
    let dir = repo();
    let root = dir.path();
    checked(run(root, &["pack", "--revision", "published"]));
    assert_eq!(
        checked(run(root, &["search", "--", "-- no-transaction"])),
        "10_a.up.sql:1:-- no-transaction\n",
        "search archived lines"
    );
    assert_eq!(
        checked(run(root, &["search", "'b'"])),
        "10_a.down.sql:1:select 'b';\n",
        "search rollback-only SQL"
    );
    assert_eq!(
        checked(run(root, &["search", "--limit", "1", "select"])),
        "2_late.sql:1:select 'late';\n",
        "bound search"
    );
}
