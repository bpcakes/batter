use super::{minimal_project, write_json};
use crate::git::Revision;
use crate::schema::index::Postgres;
use crate::schema::inputs::{RefreshWorktree, Worktree};
use crate::schema::objects::{
    GeneratedKind, IdentityKind, RelationKind, RowSecurity, Table, TriggerState,
    normalize_signature,
};
use crate::schema::paths::{HashBudget, ProjectPaths};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

#[test]
fn normalize_signature_trims_punctuation_whitespace_and_keeps_quoted_and_multiword_types() {
    assert_eq!(
        normalize_signature("  public.f( bigint , integer )  "),
        "public.f(bigint,integer)",
        "strip whitespace around parentheses and commas"
    );
    assert_eq!(
        normalize_signature("public.f(timestamp with time zone,  double precision)"),
        "public.f(timestamp with time zone,double precision)",
        "preserve internal spaces in multi-word SQL types"
    );
    assert_eq!(
        normalize_signature("\"odd, schema\".\"odd, fn\"( int8 , \"a, b\" )"),
        "\"odd, schema\".\"odd, fn\"(int8,\"a, b\")",
        "preserve content inside quoted identifiers"
    );
}

#[test]
fn revision_label_formats_clean_dirty_and_worktree_without_short_oid_panics() {
    let clean = Revision::Commit {
        head: "0123456789abcdef".into(),
    };
    assert_eq!(clean.label("shop"), "shop@0123456789", "clean commit");
    let short = Revision::Commit { head: "abc".into() };
    assert_eq!(short.label("shop"), "shop@abc", "short commit never panics");
    let dirty = Revision::Dirty {
        head: "0123456789abcdef".into(),
        input_digest: "fedcba9876543210".into(),
    };
    assert_eq!(
        dirty.label("shop"),
        "shop@0123456789+dirty-fedcba987654",
        "dirty commit"
    );
    let worktree = Revision::Worktree {
        input_digest: "fedcba9876543210".into(),
    };
    assert_eq!(
        worktree.label("shop"),
        "shop@worktree-fedcba987654",
        "non-git worktree"
    );
}

#[test]
fn rejects_invalid_enum_values_and_unknown_fields() {
    assert_eq!(
        serde_json::from_str::<RelationKind>("\"materialized view\"").unwrap(),
        RelationKind::MaterializedView,
        "valid relation kind"
    );
    assert_eq!(
        serde_json::from_str::<RowSecurity>("\"forced\"").unwrap(),
        RowSecurity::Forced,
        "valid rls"
    );
    assert_eq!(
        serde_json::from_str::<TriggerState>("\"D\"").unwrap(),
        TriggerState::Disabled,
        "valid trigger state"
    );
    assert_eq!(
        serde_json::from_str::<IdentityKind>("\"ALWAYS\"").unwrap(),
        IdentityKind::Always,
        "valid identity kind"
    );
    assert_eq!(
        serde_json::from_str::<GeneratedKind>("\"VIRTUAL\"").unwrap(),
        GeneratedKind::Virtual,
        "valid generated kind"
    );
    assert!(
        serde_json::from_str::<TriggerState>("\"X\"").is_err(),
        "reject unknown trigger state"
    );
    assert!(
        serde_json::from_str::<RelationKind>("\"sequence\"").is_err(),
        "reject unknown relation kind"
    );
    assert!(
        serde_json::from_str::<Table>(
            r#"{"schema":"p","name":"t","kind":"table","rls":"off","columns":[],"primary_key":null,"constraints":[],"references":[],"indexes":[],"triggers":[],"policies":[],"definition":null,"extra":1}"#
        )
        .is_err(),
        "deny unknown fields on table"
    );
}

#[test]
fn rejects_config_violations_duplicate_keys_catalogs_and_target_overlap() {
    let temp = minimal_project();
    let root = temp.path();
    let original: Value =
        serde_json::from_slice(&fs::read(root.join("batter.json")).unwrap()).unwrap();

    fs::write(
        root.join("batter.json"),
        r#"{"schema":{"project":"tea","postgres_major":18,"setup":"setup.sh","setup_revision":"v1","inputs":["runner.rs"],"dependencies":["Cargo.lock"],"ledgers":{"public._sqlx_migrations":{"catalogs":["migrations"]},"public._sqlx_migrations":{"catalogs":[],"includes_dependencies":true}}}}"#,
    )
    .unwrap();
    assert!(
        Worktree::read(root)
            .err()
            .expect("duplicate JSON ledger key must fail")
            .chain()
            .any(|cause| cause.to_string().contains("duplicate key")),
        "reject duplicate JSON ledger keys during parsing"
    );

    let mut duplicate = original.clone();
    duplicate["schema"]["ledgers"]["jobs.migrations"] = json!({ "catalogs": ["migrations"] });
    write_json(&root.join("batter.json"), &duplicate);
    assert!(
        Worktree::read(root)
            .err()
            .expect("duplicate catalog must fail")
            .to_string()
            .contains("listed more than once"),
        "reject duplicate catalog across ledgers"
    );

    let mut dir_setup = original.clone();
    dir_setup["schema"]["setup"] = json!("objects");
    write_json(&root.join("batter.json"), &dir_setup);
    assert!(
        Worktree::read(root)
            .err()
            .expect("directory setup must fail")
            .to_string()
            .contains("expected a regular file"),
        "reject directory as setup"
    );

    let mut file_managed = original.clone();
    file_managed["schema"]["managed"]["user"]["routines"] = json!("runner.rs");
    write_json(&root.join("batter.json"), &file_managed);
    assert!(
        Worktree::read(root)
            .err()
            .expect("file managed dir must fail")
            .to_string()
            .contains("expected a directory"),
        "reject file as managed directory"
    );

    let mut target_input = original.clone();
    fs::create_dir_all(root.join("target")).unwrap();
    target_input["schema"]["inputs"] = json!(["target"]);
    write_json(&root.join("batter.json"), &target_input);
    assert!(
        Worktree::read(root)
            .err()
            .expect("target overlap must fail")
            .to_string()
            .contains("overlaps the generated index"),
        "reject target directory in inputs"
    );

    let mut bad_managed_schema = original;
    bad_managed_schema["schema"]["managed"] = json!({ "bad.schema": { "routines": "objects" } });
    write_json(&root.join("batter.json"), &bad_managed_schema);
    assert!(
        Worktree::read(root)
            .err()
            .expect("invalid managed schema must fail")
            .to_string()
            .contains("invalid managed schema"),
        "reject dot in managed schema key"
    );
}

#[test]
fn rejects_symlinks_filesystem_aliases_and_tracks_executable_bits() {
    let temp = minimal_project();
    let root = temp.path();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.rs"), "secret").unwrap();
    symlink(outside.path(), root.join("linked")).unwrap();

    let original: Value =
        serde_json::from_slice(&fs::read(root.join("batter.json")).unwrap()).unwrap();
    let mut parent_link = original.clone();
    parent_link["schema"]["inputs"] = json!(["linked/secret.rs"]);
    write_json(&root.join("batter.json"), &parent_link);
    assert!(
        Worktree::read(root)
            .err()
            .expect("intermediate symlink must fail")
            .to_string()
            .contains("symbolic link"),
        "reject intermediate symlink in input path"
    );

    write_json(&root.join("batter.json"), &original);
    Postgres::refresh(
        RefreshWorktree::read(root).unwrap(),
        std::iter::empty::<(OsString, OsString)>(),
    )
    .unwrap();

    let runner = root.join("runner.rs");
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
    let after_chmod = Worktree::read(root).unwrap();
    assert!(
        Postgres::open(&after_chmod)
            .err()
            .expect("chmod +x must invalidate index")
            .to_string()
            .contains("stale"),
        "owner executable bit change invalidates fingerprint"
    );
    Postgres::refresh(
        RefreshWorktree::read(root).unwrap(),
        std::iter::empty::<(OsString, OsString)>(),
    )
    .unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o700)).unwrap();
    Postgres::open(&Worktree::read(root).unwrap())
        .expect("group/other executable bits align with Git and do not invalidate index");
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o644)).unwrap();

    fs::hard_link(
        root.join("target/batter/schema.json"),
        root.join("index-alias.json"),
    )
    .unwrap();
    let mut hardlink_input = original.clone();
    hardlink_input["schema"]["inputs"] = json!(["index-alias.json"]);
    write_json(&root.join("batter.json"), &hardlink_input);
    assert!(
        Worktree::read(root)
            .err()
            .expect("hardlink alias to schema.json must fail")
            .to_string()
            .contains("overlaps the generated index"),
        "reject filesystem identity alias to generated index"
    );

    if fs::symlink_metadata(root.join("MIGRATIONS")).is_ok() {
        let mut case_alias = original.clone();
        case_alias["schema"]["inputs"] = json!(["target/BATTER"]);
        write_json(&root.join("batter.json"), &case_alias);
        assert!(
            Worktree::read(root)
                .err()
                .expect("case-insensitive target/BATTER must fail")
                .to_string()
                .contains("overlaps the generated index"),
            "reject case-insensitive target/BATTER overlap"
        );
        let mut case_catalog = original.clone();
        case_catalog["schema"]["ledgers"]["public._sqlx_migrations"] =
            json!({ "catalogs": ["MIGRATIONS"] });
        let mut case_input = original.clone();
        case_input["schema"]["inputs"] = json!(["RUNNER.rs"]);
        for (config, label) in [(case_catalog, "catalog"), (case_input, "input")] {
            write_json(&root.join("batter.json"), &config);
            assert!(
                Worktree::read(root)
                    .err()
                    .unwrap_or_else(|| panic!("case-variant {label} must fail"))
                    .to_string()
                    .contains("exact on-disk name"),
                "reject case-variant {label} that git status would not match"
            );
        }
    }

    write_json(&root.join("batter.json"), &original);
    fs::remove_dir_all(root.join("target")).unwrap();
    symlink(outside.path(), root.join("target")).unwrap();
    assert!(
        Worktree::read(root)
            .err()
            .expect("symlinked target must fail")
            .to_string()
            .contains("symbolic link"),
        "reject symlinked target directory"
    );
}

#[test]
fn streaming_hash_enforces_entry_and_byte_budgets_during_directory_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("big.bin"), vec![b'x'; 64]).unwrap();
    fs::create_dir(root.join("many")).unwrap();
    for i in 0..8 {
        fs::write(root.join(format!("many/f{i}.txt")), "x").unwrap();
    }
    let project = ProjectPaths::open(root).unwrap();
    let mut nested = BTreeSet::new();
    let mut byte_budget = HashBudget::new(32, 10);
    assert!(
        project
            .hash_paths(
                b"test",
                [Path::new("big.bin")],
                &mut byte_budget,
                &mut nested
            )
            .is_err(),
        "reject input exceeding byte budget"
    );
    let mut entry_budget = HashBudget::new(1024, 0);
    assert!(
        project
            .hash_paths(
                b"test",
                [Path::new("big.bin")],
                &mut entry_budget,
                &mut nested
            )
            .is_err(),
        "reject input exceeding entry budget"
    );
    let mut flat_budget = HashBudget::new(1024, 5);
    assert!(
        project
            .hash_paths(b"test", [Path::new("many")], &mut flat_budget, &mut nested)
            .is_err(),
        "reject flat directory exceeding remaining entry budget"
    );
}

#[test]
fn skipped_git_marker_matches_volume_case_and_does_not_exhaust_entry_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let nested_dir = root.join("nested");
    fs::create_dir_all(nested_dir.join(".git")).unwrap();
    fs::write(nested_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let project = ProjectPaths::open(root).unwrap();
    let mut nested = BTreeSet::new();
    let mut exact_budget = HashBudget::new(1024, 1);
    project
        .hash_paths(
            b"test",
            [Path::new("nested")],
            &mut exact_budget,
            &mut nested,
        )
        .expect("skipped .git entry must not consume the remaining entry budget");
    assert!(
        nested.contains(Path::new("nested")),
        "record nested repository directory"
    );

    let upper_dir = root.join("upper");
    fs::create_dir_all(upper_dir.join(".GIT")).unwrap();
    fs::write(upper_dir.join(".GIT/HEAD"), "ref: refs/heads/main\n").unwrap();
    let case_insensitive = fs::symlink_metadata(upper_dir.join(".git")).is_ok();
    let mut upper_nested = BTreeSet::new();
    let mut upper_budget = HashBudget::new(1024, 1);
    let result = project.hash_paths(
        b"test",
        [Path::new("upper")],
        &mut upper_budget,
        &mut upper_nested,
    );
    if case_insensitive {
        result.expect("case-insensitive .GIT marker must be skipped like .git");
        assert!(
            upper_nested.contains(Path::new("upper")),
            "record case-insensitive .GIT directory as nested repository"
        );
    } else {
        assert!(
            result.is_err(),
            "case-sensitive volume must still hash a non-marker .GIT directory"
        );
        assert!(
            upper_nested.is_empty(),
            "case-sensitive volume must not treat .GIT as a git marker"
        );
    }
}
