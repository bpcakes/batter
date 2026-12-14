//! Direct SQLx macros must never bypass an adopted bundle.

#![allow(clippy::unwrap_used, reason = "a panic fails the source check")]

#[path = "panic_hook_ownership/inventory.rs"]
mod inventory;
#[path = "panic_hook_ownership/modules.rs"]
mod modules;

use proc_macro2::TokenTree;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use syn::ext::IdentExt;
use syn::parse::{ParseStream, Parser};
use syn::{LitStr, Macro, Token, UseRename, punctuated::Punctuated, visit::Visit};

#[derive(Default)]
struct Macros {
    aliases: BTreeSet<String>,
    calls: Vec<Macro>,
}

// Macro arms can mix arbitrary tokens with calls. Walking groups leaves literals intact.
fn nested_calls(input: ParseStream<'_>) -> syn::Result<Vec<Macro>> {
    let mut calls = Vec::new();
    while !input.is_empty() {
        if input.peek(syn::Ident) && input.peek2(Token![!]) && input.fork().parse::<Macro>().is_ok()
        {
            calls.push(input.parse()?);
        } else if let TokenTree::Group(group) = input.parse()? {
            calls.extend(nested_calls.parse2(group.stream())?);
        }
    }
    Ok(calls)
}

impl<'ast> Visit<'ast> for Macros {
    fn visit_use_rename(&mut self, rename: &'ast UseRename) {
        if rename.ident.unraw() == "migrate" {
            self.aliases.insert(rename.rename.unraw().to_string());
        }
    }

    fn visit_macro(&mut self, call: &'ast Macro) {
        self.calls.push(call.clone());
        for nested in call.parse_body_with(nested_calls).expect("macro body") {
            self.visit_macro(&nested);
        }
    }
}

fn direct_bundles(source: &str) -> Vec<PathBuf> {
    let mut macros = Macros::default();
    macros.visit_file(&syn::parse_file(source).expect("valid Rust source"));
    let mut paths = Vec::new();
    for call in macros.calls {
        let name = call.path.segments.last().expect("macro path").ident.unraw();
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
            macro_rules! wrap {
                () => {{ sqlx::r#migrate!("wrapped") }};
            }
            register!(schema => [apply!("registered")]);
        }
    "##;
    assert_eq!(
        direct_bundles(source),
        [
            "./migrations",
            "../../migrations",
            "other",
            "migrations",
            "wrapped",
            "registered"
        ]
        .map(PathBuf::from),
        "check real calls including aliases and nested expressions"
    );
}
