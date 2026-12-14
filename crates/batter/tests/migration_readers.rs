//! Direct SQLx macros must never bypass an adopted bundle.

#![allow(clippy::unwrap_used, reason = "a panic fails the source check")]

#[path = "panic_hook_ownership/workspace.rs"]
mod workspace;

use proc_macro2::TokenTree;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use syn::ext::IdentExt;
use syn::parse::{ParseStream, Parser};
use syn::{ItemUse, LitStr, Macro, Token, UseTree, punctuated::Punctuated, visit::Visit};

struct Macros {
    sqlx_crates: BTreeSet<String>,
    strict_aliases: BTreeSet<String>,
    candidate_aliases: BTreeSet<String>,
    calls: Vec<Macro>,
}

impl Default for Macros {
    fn default() -> Self {
        Self {
            sqlx_crates: BTreeSet::from(["sqlx".to_owned()]),
            strict_aliases: BTreeSet::new(),
            candidate_aliases: BTreeSet::new(),
            calls: Vec::new(),
        }
    }
}

impl Macros {
    fn record_use(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.unraw().to_string());
                self.record_use(&path.tree, prefix);
                prefix.pop();
            }
            UseTree::Name(name) => {
                let ident = name.ident.unraw().to_string();
                if ident == "migrate" && prefix.iter().any(|segment| segment == "sqlx") {
                    self.strict_aliases.insert(ident);
                }
            }
            UseTree::Rename(rename) => {
                let ident = rename.ident.unraw().to_string();
                let alias = rename.rename.unraw().to_string();
                if (ident == "sqlx" && prefix.is_empty())
                    || (ident == "self" && prefix.as_slice() == ["sqlx"])
                {
                    self.sqlx_crates.insert(alias);
                } else if ident == "migrate" {
                    if prefix.iter().any(|segment| segment == "sqlx") {
                        self.strict_aliases.insert(alias);
                    } else {
                        self.candidate_aliases.insert(alias);
                    }
                }
            }
            UseTree::Glob(_) => {
                if prefix.iter().any(|segment| segment == "sqlx") {
                    self.strict_aliases.insert("migrate".to_owned());
                }
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.record_use(item, prefix);
                }
            }
        }
    }
}

// Macro arms can mix arbitrary tokens with calls. Walking groups leaves literals intact.
fn nested_calls(input: ParseStream<'_>) -> syn::Result<Vec<Macro>> {
    let mut calls = Vec::new();
    while !input.is_empty() {
        if (input.peek(Token![::]) || input.peek(syn::Ident::peek_any))
            && input.fork().parse::<Macro>().is_ok()
        {
            calls.push(input.parse()?);
        } else if let TokenTree::Group(group) = input.parse()? {
            calls.extend(nested_calls.parse2(group.stream())?);
        }
    }
    Ok(calls)
}

impl<'ast> Visit<'ast> for Macros {
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        let mut prefix = Vec::new();
        self.record_use(&item.tree, &mut prefix);
    }

    fn visit_macro(&mut self, call: &'ast Macro) {
        self.calls.push(call.clone());
        for nested in call.parse_body_with(nested_calls).expect("macro body") {
            self.visit_macro(&nested);
        }
    }
}

enum MatchKind {
    Strict,
    Candidate,
    Other,
}

fn classify(call: &Macro, macros: &Macros) -> MatchKind {
    let segments: Vec<_> = call
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.unraw().to_string())
        .collect();
    let Some(last) = segments.last() else {
        return MatchKind::Other;
    };
    if segments.len() == 1 {
        if macros.strict_aliases.contains(last) {
            MatchKind::Strict
        } else if last == "migrate" || macros.candidate_aliases.contains(last) {
            MatchKind::Candidate
        } else {
            MatchKind::Other
        }
    } else if last == "migrate"
        && segments[..segments.len() - 1]
            .iter()
            .any(|segment| macros.sqlx_crates.contains(segment))
    {
        MatchKind::Strict
    } else if last == "migrate" {
        MatchKind::Candidate
    } else {
        MatchKind::Other
    }
}

fn direct_bundles(source: &str) -> Vec<PathBuf> {
    let mut macros = Macros::default();
    macros.visit_file(&syn::parse_file(source).expect("valid Rust source"));
    let mut paths = Vec::new();
    for call in &macros.calls {
        let parsed = call.parse_body_with(Punctuated::<LitStr, Token![,]>::parse_terminated);
        let args = match classify(call, &macros) {
            MatchKind::Strict => parsed.expect("expected a literal SQLx migration path"),
            MatchKind::Candidate => match parsed {
                Ok(args) => args,
                Err(_) => continue,
            },
            MatchKind::Other => continue,
        };
        paths.push(
            args.first()
                .map_or_else(|| PathBuf::from("migrations"), |path| path.value().into()),
        );
    }
    paths
}

#[test]
fn adopted_bundles_are_read_only_through_generated_expressions() {
    let root = workspace::workspace_root();
    let registry: BTreeMap<PathBuf, Vec<PathBuf>> =
        serde_json::from_str(include_str!("../../../scripts/migration_readers.json"))
            .expect("migration reader registry");
    let adopted: BTreeSet<_> = registry
        .keys()
        .map(|bundle| root.join(bundle).canonicalize().expect("declared bundle"))
        .collect();
    let mut violations = Vec::new();
    for member in workspace::members(&root) {
        let package = root.join(member);
        let mut sources = Vec::new();
        workspace::rust_sources(&package, &mut sources);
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
        use sqlx as db;
        use sqlx::migrate as apply;
        fn f() {
            let _ = (r#"sqlx::migrate!("./migrations")"#, '"', "https://x");
            /* sqlx::migrate!("ignored") */
            include!(concat!(env!("OUT_DIR"), "/", "app.rs"));
            sqlx::migrate!("./migrations",);
            apply![r#"../../migrations"#];
            ::sqlx::migrate! { "other" }
            db::migrate!("aliased_crate");
            assert!(migrate!());
            other_crate::migrate!(pool, 42);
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
            "aliased_crate",
            "migrations",
            "wrapped",
            "registered"
        ]
        .map(PathBuf::from),
        "check real calls including aliases and nested expressions"
    );
}

#[test]
#[should_panic(expected = "expected a literal SQLx migration path")]
fn non_literal_sqlx_migrate_fails_closed() {
    let _ = direct_bundles(r#"fn f() { sqlx::migrate!(concat!("./", "migrations")); }"#);
}
