//! Direct SQLx macros must never bypass an adopted bundle.

#![allow(clippy::unwrap_used, reason = "a panic fails the source check")]

#[path = "panic_hook_ownership/inventory.rs"]
mod inventory;
#[path = "panic_hook_ownership/modules.rs"]
mod modules;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use syn::{Expr, LitStr, Macro, Token, UseRename, punctuated::Punctuated, visit::Visit};

#[derive(Default)]
struct Macros {
    aliases: BTreeSet<String>,
    calls: Vec<Macro>,
}

impl<'ast> Visit<'ast> for Macros {
    fn visit_use_rename(&mut self, rename: &'ast UseRename) {
        if rename.ident == "migrate" {
            self.aliases.insert(rename.rename.to_string());
        }
    }

    fn visit_macro(&mut self, call: &'ast Macro) {
        self.calls.push(call.clone());
        if let Ok(args) = call.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
            for arg in args {
                self.visit_expr(&arg);
            }
        }
    }
}

fn direct_bundles(source: &str) -> Vec<PathBuf> {
    let mut macros = Macros::default();
    macros.visit_file(&syn::parse_file(source).expect("valid Rust source"));
    let mut paths = Vec::new();
    for call in macros.calls {
        let name = &call.path.segments.last().expect("macro path").ident;
        if name != "migrate" && !macros.aliases.contains(&name.to_string()) {
            continue;
        }
        let args = call
            .parse_body_with(Punctuated::<LitStr, Token![,]>::parse_terminated)
            .expect("expected a literal SQLx migration path");
        paths.push(
            args.first()
                .map_or_else(|| PathBuf::from("migrations"), |path| path.value().into()),
        );
    }
    paths
}

#[test]
fn adopted_bundles_are_read_only_through_generated_expressions() {
    let root = inventory::workspace_root();
    let registry: BTreeMap<PathBuf, Vec<PathBuf>> =
        serde_json::from_str(include_str!("../../../scripts/migration_readers.json"))
            .expect("migration reader registry");
    let adopted: BTreeSet<_> = registry
        .keys()
        .map(|bundle| root.join(bundle).canonicalize().expect("declared bundle"))
        .collect();
    let mut violations = Vec::new();
    for member in inventory::members(&root) {
        let package = root.join(member);
        let mut sources = Vec::new();
        inventory::rust_sources(&package, &mut sources);
        for (path, source) in sources {
            if !source.contains("migrate") {
                continue;
            }
            for bundle in direct_bundles(&source) {
                if let Ok(target) = package.join(&bundle).canonicalize()
                    && adopted.contains(&target)
                {
                    violations.push((path.clone(), bundle));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "use the generated SQLx expressions: {violations:?}"
    );
}

#[test]
fn rust_syntax_distinguishes_calls_from_text() {
    let source = r##"
        use sqlx::migrate as apply;
        fn f() {
            let _ = (r#"sqlx::migrate!("./migrations")"#, '"', "https://x");
            /* sqlx::migrate!("ignored") */
            include!(concat!(env!("OUT_DIR"), "/", "app.rs"));
            sqlx::migrate!("./migrations",);
            apply![r#"../../migrations"#];
            ::sqlx::migrate! { "other" }
            assert!(migrate!());
        }
    "##;
    assert_eq!(
        direct_bundles(source),
        ["./migrations", "../../migrations", "other", "migrations"].map(PathBuf::from),
        "check real calls including aliases and nested expressions"
    );
}
