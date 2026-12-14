use super::{checked, git, repo, run};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn rejected(root: &Path, args: &[&str], expected: &str) {
    let result = run(root, args);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "unexpected success for {args:?}");
    assert!(error.contains(expected), "expected {expected:?} in {error}");
}

fn git_with_stdin(root: &Path, args: &[&str], stdin_bytes: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start git");
    child
        .stdin
        .take()
        .expect("git stdin")
        .write_all(stdin_bytes)
        .expect("write git stdin");
    checked(child.wait_with_output().expect("wait git"))
        .trim()
        .to_owned()
}

#[test]
fn git_snapshots_stay_case_sensitive_and_enforce_pack_limits() {
    let dir = repo();
    let root = dir.path();
    let sql = git_with_stdin(root, &["hash-object", "-w", "--stdin"], b"SELECT 1;");
    let note = git_with_stdin(root, &["hash-object", "-w", "--stdin"], b"notes");

    let legacy_mig_tree = git_with_stdin(
        root,
        &["mktree"],
        format!(
            "100644 blob {sql}\t1_init.sql\n100644 blob {note}\tREADME.md\n100644 blob {note}\treadme.md\n"
        )
        .as_bytes(),
    );
    let legacy_root_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("040000 tree {legacy_mig_tree}\tmigrations\n").as_bytes(),
    );
    let legacy_commit = git(root, &["commit-tree", &legacy_root_tree, "-m", "legacy"]);
    assert_eq!(
        checked(run(root, &["list", "--at", legacy_commit.trim()])),
        "1_init.sql\n",
        "case-colliding ignored files in Git must not collide on case-insensitive hosts"
    );

    let empty_inv = git_with_stdin(
        root,
        &["hash-object", "-w", "--stdin"],
        br#"{"format":1,"packs":[]}"#,
    );
    let stray_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("100644 blob {note}\tstray.txt\n").as_bytes(),
    );
    let case_mig_tree = git_with_stdin(
        root,
        &["mktree"],
        format!(
            "100644 blob {sql}\t1_init.sql\n100644 blob {empty_inv}\thistory.json\n040000 tree {stray_tree}\tHistory\n"
        )
        .as_bytes(),
    );
    let case_root_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("040000 tree {case_mig_tree}\tmigrations\n").as_bytes(),
    );
    let case_commit = git(root, &["commit-tree", &case_root_tree, "-m", "case dir"]);
    rejected(
        root,
        &["verify", "--at", case_commit.trim()],
        "expected a regular file: History",
    );

    let oversized = vec![0_u8; 64 * 1024 * 1024 + 1];
    let big_blob = git_with_stdin(root, &["hash-object", "-w", "--stdin"], &oversized);
    let hash = "a".repeat(64);
    let inv = format!(
        r#"{{"format":1,"packs":[{{"revision":"{}","sha256":"{hash}","files":1}}]}}"#,
        "b".repeat(40)
    );
    let inv_blob = git_with_stdin(root, &["hash-object", "-w", "--stdin"], inv.as_bytes());
    let history_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("100644 blob {big_blob}\t{hash}.tar.zst\n").as_bytes(),
    );
    let big_mig_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("100644 blob {inv_blob}\thistory.json\n040000 tree {history_tree}\thistory\n")
            .as_bytes(),
    );
    let big_root_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("040000 tree {big_mig_tree}\tmigrations\n").as_bytes(),
    );
    let big_commit = git(root, &["commit-tree", &big_root_tree, "-m", "oversized"]);
    rejected(
        root,
        &["verify", "--at", big_commit.trim()],
        "compressed pack exceeds 64 MiB",
    );
}

#[test]
fn pack_handles_literal_glob_paths_and_rejects_symlinked_parents() {
    let dir = tempfile::tempdir().expect("create fixture checkout");
    let root = dir.path();
    git(root, &["init", "-q"]);
    let bundle = root.join("apps/[v1]/migrations");
    std::fs::create_dir_all(&bundle).expect("create glob-named bundle");
    std::fs::write(bundle.join("1_init.sql"), "SELECT 1;\n").expect("write migration");
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "release"]);
    git(root, &["tag", "v1"]);
    checked(run(root, &["init", "--dir", "apps/[v1]/migrations"]));
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "adopt"]);

    checked(run(
        root,
        &["pack", "--dir", "apps/[v1]/migrations", "--revision", "v1"],
    ));
    checked(run(
        root,
        &["verify", "--dir", "apps/[v1]/migrations", "--base", "HEAD"],
    ));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("apps/[v1]"), root.join("apps/link"))
            .expect("symlink bundle parent");
        rejected(
            root,
            &["pack", "--dir", "apps/link/migrations", "--revision", "v1"],
            "symbolic link in migration path",
        );
    }
}

#[test]
fn non_utf8_history_entry_fails_for_empty_inventories_and_plain_bundles() {
    let dir = repo();
    let root = dir.path();
    let sql = git_with_stdin(root, &["hash-object", "-w", "--stdin"], b"SELECT 1;");
    let stray = git_with_stdin(root, &["hash-object", "-w", "--stdin"], b"stray");
    let empty_inv = git_with_stdin(
        root,
        &["hash-object", "-w", "--stdin"],
        br#"{"format":1,"packs":[]}"#,
    );

    let mut bad_history_input = format!("100644 blob {stray}\t").into_bytes();
    bad_history_input.extend_from_slice(&[0xff, b'\0']);
    let bad_history_tree = git_with_stdin(root, &["mktree", "-z"], &bad_history_input);

    let adopted_mig_tree = git_with_stdin(
        root,
        &["mktree"],
        format!(
            "100644 blob {sql}\t1_init.sql\n100644 blob {empty_inv}\thistory.json\n040000 tree {bad_history_tree}\thistory\n"
        )
        .as_bytes(),
    );
    let adopted_root_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("040000 tree {adopted_mig_tree}\tmigrations\n").as_bytes(),
    );
    let adopted_commit = git(root, &["commit-tree", &adopted_root_tree, "-m", "bad hist"]);
    rejected(
        root,
        &["verify", "--at", adopted_commit.trim()],
        "non-UTF-8 filename",
    );
    rejected(
        root,
        &["list", "--archived", "--at", adopted_commit.trim()],
        "non-UTF-8 filename",
    );

    let plain_mig_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("100644 blob {sql}\t1_init.sql\n040000 tree {bad_history_tree}\thistory\n")
            .as_bytes(),
    );
    let plain_root_tree = git_with_stdin(
        root,
        &["mktree"],
        format!("040000 tree {plain_mig_tree}\tmigrations\n").as_bytes(),
    );
    let plain_commit = git(root, &["commit-tree", &plain_root_tree, "-m", "plain hist"]);
    rejected(
        root,
        &["verify", "--at", plain_commit.trim()],
        "unexpected history in plain bundle",
    );
}
