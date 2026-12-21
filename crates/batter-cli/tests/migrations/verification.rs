use super::{checked, commit, git, repo, run};
use std::fs;
use std::path::Path;

const COMMITTED: &[&str] = &["verify", "--at", "HEAD", "--base", "HEAD^"];

fn rejected(root: &Path, args: &[&str], expected: &str) {
    let result = run(root, args);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "unexpected success for {args:?}");
    assert!(error.contains(expected), "expected {expected:?} in {error}");
}

fn misattribute(root: &Path, revision: &str) {
    checked(run(root, &["pack", "--revision", "published"]));
    let path = root.join("migrations/history.json");
    let bytes = fs::read(&path).expect("read packed inventory");
    let mut inventory: serde_json::Value = serde_json::from_slice(&bytes).expect("parse inventory");
    inventory["packs"][0]["revision"] = revision.trim().into();
    fs::write(path, inventory.to_string()).expect("change only the release reference");
    commit(root);
    checked(run(root, &["verify", "--at", "HEAD"]));
}

#[test]
fn release_with_identical_sql_must_be_an_ancestor() {
    let dir = repo();
    let root = dir.path();
    let unrelated = git(
        root,
        &["commit-tree", "published^{tree}", "-m", "unrelated"],
    );
    misattribute(root, &unrelated);
    rejected(root, COMMITTED, "must be an ancestor");
}

#[test]
fn valid_ancestor_must_match_the_pack_membership() {
    let dir = repo();
    let root = dir.path();
    let includes_late_sql = git(root, &["rev-parse", "HEAD"]);
    misattribute(root, &includes_late_sql);
    rejected(root, COMMITTED, "2_late.sql is missing from release pack");
}

#[test]
fn pack_cannot_claim_an_older_release_than_its_members() {
    let dir = repo();
    let root = dir.path();
    fs::write(root.join("migrations/11_b.sql"), "select 'c';").unwrap();
    commit(root);
    git(root, &["tag", "-f", "published"]);
    let before_11 = git(root, &["rev-parse", "HEAD^"]);
    misattribute(root, &before_11);
    rejected(root, COMMITTED, "pack contains files absent from release");
}

#[test]
fn deleting_reader_inventory_cannot_turn_an_adopted_bundle_into_a_legacy_one() {
    let dir = repo();
    let root = dir.path();
    checked(run(root, &["list", "--at", "published"]));
    fs::remove_file(root.join("migrations/history.json")).unwrap();
    commit(root);
    rejected(root, COMMITTED, "cannot remove history.json");
}

#[test]
fn committed_comparison_uses_git_bytes_even_on_a_crlf_checkout() {
    let dir = repo();
    let root = dir.path();
    let loose = root.join("migrations/2_late.sql");
    fs::write(&loose, b"SELECT 2;\r\n").unwrap();
    commit(root);
    checked(run(root, &["pack", "--revision", "published"]));
    fs::write(
        root.join(".gitattributes"),
        "migrations/2_late.sql text eol=crlf\n",
    )
    .unwrap();
    git(root, &["add", "--renormalize", "migrations/2_late.sql"]);
    commit(root);
    assert_eq!(
        fs::read(&loose).unwrap(),
        b"SELECT 2;\r\n",
        "checkout bytes"
    );
    assert_eq!(
        git(root, &["show", "HEAD:migrations/2_late.sql"]),
        "SELECT 2;\n",
        "Git bytes"
    );
    checked(run(root, &["verify", "--base", "HEAD^"]));
    rejected(root, COMMITTED, "2_late.sql changed");

    git(root, &["commit", "--allow-empty", "-qm", "unchanged SQL"]);
    checked(run(root, COMMITTED));
    rejected(root, &["verify", "--base", "HEAD"], "2_late.sql changed");
}

#[test]
fn archived_git_inspection_validates_the_reserved_root() {
    let dir = repo();
    let root = dir.path();
    let history = root.join("migrations/history");
    fs::write(&history, b"unexpected").unwrap();
    commit(root);
    let args = &["list", "--archived", "--at", "HEAD"];
    rejected(root, args, "expected history directory");
    #[cfg(unix)]
    {
        fs::remove_file(&history).unwrap();
        std::os::unix::fs::symlink("history.json", &history).unwrap();
        commit(root);
        rejected(root, args, "expected history directory");
    }
    fs::remove_file(&history).unwrap();
    let inventory = root.join("migrations/history.json");
    fs::remove_file(&inventory).unwrap();
    fs::create_dir(&inventory).unwrap();
    fs::write(inventory.join("placeholder"), b"").unwrap();
    commit(root);
    rejected(root, args, "history.json must be a regular file");
}

#[test]
fn legacy_metadata_does_not_prevent_inspection_or_packing() {
    let dir = repo();
    let root = dir.path();
    let bundle = root.join("migrations");
    git(root, &["checkout", "-q", "--detach", "published"]);
    fs::write(bundle.join("notes.txt"), [0xff]).unwrap();
    fs::write(bundle.join(".gitignore"), "*.log\n").unwrap();
    commit(root);
    git(root, &["tag", "legacy"]);
    fs::remove_file(bundle.join("notes.txt")).unwrap();
    fs::remove_file(bundle.join(".gitignore")).unwrap();
    checked(run(root, &["init"]));
    commit(root);
    assert_eq!(
        checked(run(root, &["list", "--at", "legacy"])),
        "10_a.up.sql\n10_a.down.sql\n",
        "SQLx ignores legacy metadata"
    );
    checked(run(root, &["pack", "--revision", "legacy"]));
    commit(root);
    checked(run(root, COMMITTED));
}

#[test]
fn packing_rejects_git_ignored_history_packs_without_mutating_tree() {
    let dir = repo();
    let root = dir.path();
    fs::write(root.join(".gitignore"), "*.zst\n").unwrap();
    commit(root);
    rejected(root, &["pack", "--revision", "published"], "git ignores");
    assert!(
        !root.join("migrations/history").exists(),
        "no archive created when pack path is ignored"
    );
    assert!(
        root.join("migrations/10_a.up.sql").is_file(),
        "loose migration survives rejected pack"
    );

    fs::write(root.join(".gitignore"), "migrations/history/\n").unwrap();
    commit(root);
    rejected(
        &root.join("migrations"),
        &["pack", "--dir", ".", "--revision", "published"],
        "git ignores",
    );
    assert!(
        !root.join("migrations/history").exists(),
        "no archive created when history directory is ignored"
    );

    fs::write(root.join(".gitignore"), ".DS_Store\n").unwrap();
    commit(root);
    fs::write(root.join("migrations/.DS_Store"), [0xff]).unwrap();
    checked(run(root, &["pack", "--revision", "published"]));
    checked(run(root, &["verify", "--base", "HEAD"]));
}

#[test]
fn packing_requires_committed_history_inventory_even_when_ignored() {
    let dir = repo();
    let root = dir.path();
    git(root, &["checkout", "-q", "--detach", "published"]);
    fs::write(root.join(".gitignore"), "migrations/history.json\n").unwrap();
    commit(root);
    checked(run(root, &["init"]));
    rejected(
        root,
        &["pack", "--revision", "published"],
        "commit history.json before packing",
    );
    assert!(
        !root.join("migrations/history").exists(),
        "no archive created before history.json is committed"
    );
    assert!(
        root.join("migrations/10_a.up.sql").is_file(),
        "loose migration survives rejected pack"
    );
}

#[test]
fn archived_inspection_requires_adoption_on_disk_and_in_git() {
    let dir = repo();
    let root = dir.path();
    rejected(
        root,
        &["list", "--archived", "--at", "published"],
        "missing history.json",
    );
    assert_eq!(
        checked(run(root, &["list", "--archived", "--at", "HEAD"])),
        "",
        "empty inventory"
    );
    git(root, &["checkout", "-q", "--detach", "published"]);
    rejected(root, &["list", "--archived"], "missing history.json");
}

#[test]
fn missing_release_object_reports_git_failure() {
    let dir = repo();
    misattribute(dir.path(), &"a".repeat(40));
    rejected(dir.path(), COMMITTED, "git merge-base failed");
}

#[test]
fn nested_checkout_supports_parent_and_absolute_paths_even_after_removal() {
    let dir = repo();
    let root = dir.path();
    let nested = root.join("apps/service");
    fs::create_dir_all(&nested).unwrap();
    let bundle = root.join("migrations");
    let absolute = bundle.to_str().unwrap();
    let relative = "../../migrations";
    let expected = checked(run(root, &["list"]));
    for path in [relative, absolute] {
        assert_eq!(
            checked(run(&nested, &["list", "--dir", path, "--at", "HEAD"])),
            expected,
            "from {path}"
        );
    }
    checked(run(
        &nested,
        &["pack", "--dir", relative, "--revision", "published"],
    ));
    checked(run(
        &nested,
        &["verify", "--dir", absolute, "--base", "HEAD"],
    ));
    commit(root);
    fs::remove_dir_all(&bundle).unwrap();
    assert_eq!(
        checked(run(&nested, &["list", "--dir", relative, "--at", "HEAD"])),
        expected,
        "absent bundle"
    );
    rejected(
        &nested,
        &["list", "--dir", "../../../other", "--at", "HEAD"],
        "outside the worktree",
    );
    #[cfg(unix)]
    {
        for target in [root.parent().unwrap(), &nested] {
            std::os::unix::fs::symlink(target, &bundle).unwrap();
            rejected(
                &nested,
                &["list", "--dir", relative, "--at", "HEAD"],
                "symbolic link in migration path",
            );
            fs::remove_file(&bundle).unwrap();
        }
    }
}
