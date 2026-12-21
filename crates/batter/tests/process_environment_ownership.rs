//! Checks that library code accesses the environment only through the declared interface.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "panic_hook_ownership/inventory.rs"]
mod inventory;
#[path = "panic_hook_ownership/modules.rs"]
mod modules;
#[path = "process_environment_ownership/paths.rs"]
mod paths;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use inventory::{executable_roots, members, production_sources, workspace_root};

const DECLARED_SEAMS: [(&str, usize); 2] = [
    ("crates/batter-otlp/src/lib.rs", 1),
    ("crates/batter-sqlx/src/test_support/plan.rs", 1),
];

#[test]
fn every_spelling_of_an_environment_read_is_counted_and_types_and_comments_are_not() {
    for (source, count) in [
        ("fn f() { let _ = std::env::var(\"FLAG_X\"); }", 1),
        ("fn f() { let _ = ::std::env::var_os(\"X\"); }", 1),
        ("fn f() { for _ in std :: env :: vars_os() {} }", 1),
        ("fn f() { unsafe { std::env::set_var(\"A\", \"b\") } }", 1),
        (
            "fn f() { let _ = std::env::current_dir(); let _ = std::env::home_dir(); }",
            2,
        ),
        ("fn f() { let _ = std::env::temp_dir(); }", 1),
        ("use std::env;\nfn f() { let _ = env::var(\"X\"); }", 2),
        (
            "use std::env::{self as e};\nfn f() { let _ = e::var(\"X\"); }",
            1,
        ),
        (
            "use ::std::env as process;\nfn f() { let _ = process::vars(); }",
            1,
        ),
        ("use std::env::*;\nfn f() { let _ = var(\"X\"); }", 1),
        ("use std::*;\nfn f() { let _ = env::var(\"X\"); }", 2),
        (
            "use std as platform;\nfn f() { let _ = platform::env::var(\"X\"); }",
            2,
        ),
        ("extern crate std as platform;", 1),
        (
            "use{std::{env as e}};\nfn f() { let _ = e::var(\"X\"); }",
            1,
        ),
        ("fn f() { let _ = std::r#env::var(\"X\"); }", 1),
        (
            "fn f() { let r#use = std::env::var(\"X\"); let _ = r#use; }",
            1,
        ),
        (
            "macro_rules! read { ($root:ident) => { $root::env::var(\"X\") }; }",
            1,
        ),
        (
            "use std::{\n    env as e,\n    fs,\n};\nfn f() { let _ = e::var(\"X\"); }",
            1,
        ),
        ("use std::env::{var_os, VarError};", 1),
        (
            "macro_rules! read { ($f:ident) => { std::env::$f(\"X\") }; }",
            1,
        ),
    ] {
        assert_eq!(paths::reads(source), count, "{source}");
    }
    for allowed in [
        "fn f(e: std::env::VarError) {}",
        "use std::{env::VarError, ffi::OsStr};",
        "use std::env::VarError;",
        "fn f() { let _ = std::env::args(); let _ = std::env::current_exe(); }",
        "fn f(p: &str) { let _ = std::env::split_paths(p); let _ = std::env::join_paths([p]); }",
        "fn f(_: std::env::SplitPaths<'_>, _: std::env::Vars, _: std::env::VarsOs) {}",
        "/// std::env::var is read by the root, never here.\nfn f() {}",
        "// use std::env;\nfn f() {}",
        "/* std::env::var(\"X\") */ fn f() {}",
        "fn f() -> &'static str { \"std::env::var\" }",
        "fn f() -> &'static str { r#\"use std::env;\"# }",
        "fn f<'a>(x: &'a str) -> char { let _ = x; 'e' }",
        "fn f() { let _ = my_env::var(\"X\"); let _ = environment::var(); }",
        "use crate::settings::source;",
        "fn iter() -> impl Iterator<Item = u8> + use<> { [1].into_iter() }",
    ] {
        assert_eq!(paths::reads(allowed), 0, "{allowed}");
    }
}

fn scan(root: &Path) -> BTreeMap<String, usize> {
    let root = &root.canonicalize().unwrap();
    let roots = executable_roots(root);
    let mut sources = Vec::new();
    for member in members(root) {
        let source = root.join(&member).join("src");
        if member.starts_with("crates/") && source.is_dir() {
            every_file(&source, &mut sources);
        }
    }
    let mut found = BTreeMap::new();
    for (path, text) in production_sources(sources, &roots) {
        let count = paths::reads(&text);
        if count > 0 {
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            found.insert(relative, count);
        }
    }
    found
}

fn every_file(directory: &Path, found: &mut Vec<(PathBuf, String)>) {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            every_file(&path, found);
        } else if let Ok(text) = fs::read_to_string(&path) {
            found.push((path, text));
        }
    }
}

#[test]
fn no_batter_library_reads_the_process_environment_outside_its_seam() {
    let root = workspace_root();
    let declared: BTreeMap<String, usize> = DECLARED_SEAMS
        .iter()
        .map(|(path, count)| ((*path).to_owned(), *count))
        .collect();
    assert_eq!(
        scan(&root),
        declared,
        "environment reads outside the declared seam, or a seam whose count changed"
    );
    let members = members(&root);
    for package in [
        "crates/batter",
        "crates/batter-core",
        "crates/batter-migrations",
        "crates/batter-cli",
        "crates/batter-axum",
        "crates/batter-sqlx",
        "crates/batter-flags-core",
        "crates/batter-flags",
        "crates/batter-flags-postgres",
        "crates/batter-flags-cli",
        "crates/batter-otlp",
        "crates/batter-outbound-http",
    ] {
        assert!(
            members.iter().any(|member| member == package),
            "{package} is not a member"
        );
    }
    let roots = executable_roots(&root);
    assert!(roots.contains(&root.join("crates/batter/examples/http_service.rs")));
    assert!(roots.contains(&root.join("crates/batter-flags-cli/src/main.rs")));
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // Tests run as threads of one process and a clock can repeat across
        // them, so each scratch workspace also takes the next number.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("batter-env-scan-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let scratch = Self(root.canonicalize().unwrap());
        scratch.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/flags-core\", \"crates/tool\", \"runledger/native\"]\n",
        );
        for package in ["crates/flags-core", "crates/tool", "runledger/native"] {
            scratch.write(
                &format!("{package}/Cargo.toml"),
                "[package]\nname = \"scratch\"\n",
            );
        }
        scratch
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_planted_read_is_counted_and_everything_exempt_is_not() {
    let scratch = Scratch::new();
    scratch.write(
        "crates/flags-core/src/lib.rs",
        "mod reads;\nmod types;\n#[cfg(test)]\nmod tests;\n",
    );
    scratch.write(
        "crates/flags-core/src/reads.rs",
        "pub fn planted() -> bool {\n    std::env::var(\"FLAG_X\").is_ok()\n}\n",
    );
    scratch.write(
        "crates/flags-core/src/types.rs",
        "pub type Cause = std::env::VarError;\n",
    );
    scratch.write(
        "crates/flags-core/src/tests.rs",
        "fn child() -> bool { std::env::var_os(\"CHILD\").is_some() }\n",
    );
    scratch.write(
        "crates/tool/src/main.rs",
        "fn main() {\n    let _ = std::env::vars_os();\n}\n",
    );
    scratch.write(
        "runledger/native/src/lib.rs",
        "pub fn config() -> Option<String> { std::env::var(\"X\").ok() }\n",
    );
    let found = scan(&scratch.0);
    assert_eq!(
        found,
        BTreeMap::from([("crates/flags-core/src/reads.rs".to_owned(), 1)])
    );
    scratch.write(
        "crates/flags-core/src/reads.rs",
        "use std::env;\npub fn planted() -> bool {\n    env::var(\"FLAG_X\").is_ok() || std::env::var_os(\"Y\").is_some()\n}\n",
    );
    assert_eq!(
        scan(&scratch.0),
        BTreeMap::from([("crates/flags-core/src/reads.rs".to_owned(), 3)])
    );
}

#[test]
fn a_file_a_production_path_declaration_loads_is_scanned_from_any_root_spelling() {
    let scratch = Scratch::new();
    scratch.write(
        "crates/flags-core/src/lib.rs",
        "#[cfg(test)]\nmod shared;\n#[path = \"shared.rs\"]\nmod production;\n",
    );
    scratch.write(
        "crates/flags-core/src/shared.rs",
        "pub fn planted() -> bool { std::env::var_os(\"X\").is_some() }\n",
    );
    let expected = BTreeMap::from([("crates/flags-core/src/shared.rs".to_owned(), 1)]);
    assert_eq!(scan(&scratch.0), expected);
    assert_eq!(scan(&scratch.0.join("crates").join("..")), expected);
}

#[test]
fn a_file_another_crate_loads_for_production_and_a_non_rust_module_are_scanned() {
    let scratch = Scratch::new();
    scratch.write(
        "crates/flags-core/src/lib.rs",
        "#[cfg(test)]\nmod shared;\n#[path = \"ambient.inc\"]\nmod ambient;\n",
    );
    scratch.write(
        "crates/flags-core/src/shared.rs",
        "pub fn planted() -> bool { std::env::var_os(\"X\").is_some() }\n",
    );
    scratch.write(
        "crates/flags-core/src/ambient.inc",
        "pub fn ambient() -> bool { std::env::var(\"Y\").is_ok() }\n",
    );
    scratch.write(
        "crates/tool/src/main.rs",
        "#[path = \"../../flags-core/src/shared.rs\"]\nmod shared;\nfn main() {\n    let _ = shared::planted();\n}\n",
    );
    assert_eq!(
        scan(&scratch.0),
        BTreeMap::from([
            ("crates/flags-core/src/ambient.inc".to_owned(), 1),
            ("crates/flags-core/src/shared.rs".to_owned(), 1),
        ])
    );
}
