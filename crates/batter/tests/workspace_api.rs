//! Source checks for explicitly public declarations in workspace libraries.
#![allow(clippy::unwrap_used, reason = "a panic fails the source check")]

#[path = "panic_hook_ownership/inventory.rs"]
mod inventory;
#[path = "panic_hook_ownership/modules.rs"]
mod modules;

use std::collections::BTreeSet;
use syn::{
    Attribute, ImplItem, Item, Meta, Token, TraitItem, Visibility,
    punctuated::Punctuated,
    visit::{self, Visit},
};

// Existing Runledger cuts tracked in batter-cmuo. Removing an item also retires its exemption.
const LEGACY: &[(&str, &[&str])] = &[
    (
        "runledger/runledger-core/src/jobs/runtime_types.rs",
        &["retry_after", "retry_at"],
    ),
    (
        "runledger/runledger-postgres/src/jobs.rs",
        &["WorkflowRunRecord", "WorkflowStepRecord"],
    ),
    (
        "runledger/runledger-postgres/src/jobs/types/lifecycle.rs",
        &["JobProgressUpdate"],
    ),
    (
        "runledger/runledger-postgres/src/jobs/queue/lifecycle/progress.rs",
        &["update_job_progress", "update_job_progress_for_lease"],
    ),
    (
        "runledger/runledger-postgres/src/migrations.rs",
        &["migrate", "ensure_schema_compatible"],
    ),
    (
        "runledger/runledger-runtime/src/catalog/registration.rs",
        &[
            "job",
            "try_job",
            "job_with_definition_overrides",
            "try_job_with_definition_overrides",
        ],
    ),
];

fn contains(meta: &Meta, name: &str) -> bool {
    if meta.path().is_ident(name) {
        return true;
    }
    if let Meta::List(list) = meta
        && list.path.is_ident("cfg_attr")
    {
        return list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .expect("valid cfg_attr")
            .iter()
            .skip(1)
            .any(|inner| contains(inner, name));
    }
    false
}

#[derive(Default)]
struct PublicAttributes {
    deprecated: Vec<String>,
    open_enums: Vec<String>,
}

impl PublicAttributes {
    fn record(&mut self, attrs: &[Attribute], name: impl ToString) {
        if attrs.iter().any(|a| contains(&a.meta, "deprecated")) {
            self.deprecated.push(name.to_string());
        }
    }

    fn record_public(&mut self, vis: &Visibility, attrs: &[Attribute], name: impl ToString) {
        if matches!(vis, Visibility::Public(_)) {
            self.record(attrs, name);
        }
    }

    fn fields<'a>(
        &mut self,
        fields: impl Iterator<Item = (usize, &'a syn::Field)>,
        owner: &syn::Ident,
    ) {
        for (index, field) in fields {
            let name = field
                .ident
                .as_ref()
                .map_or_else(|| index.to_string(), ToString::to_string);
            self.record(&field.attrs, format!("{owner}.{name}"));
        }
    }
}

impl<'ast> Visit<'ast> for PublicAttributes {
    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if matches!(item.vis, Visibility::Public(_)) {
            self.record(&item.attrs, &item.ident);
            if item
                .attrs
                .iter()
                .any(|a| contains(&a.meta, "non_exhaustive"))
            {
                self.open_enums.push(item.ident.to_string());
            }
            for variant in &item.variants {
                self.record(&variant.attrs, format!("{}::{}", item.ident, variant.ident));
                self.fields(variant.fields.iter().enumerate(), &variant.ident);
            }
        }
        visit::visit_item_enum(self, item);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if matches!(item.vis, Visibility::Public(_)) {
            self.record(&item.attrs, &item.ident);
            self.fields(
                item.fields
                    .iter()
                    .enumerate()
                    .filter(|(_, field)| matches!(field.vis, Visibility::Public(_))),
                &item.ident,
            );
        }
        visit::visit_item_struct(self, item);
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if matches!(item.vis, Visibility::Public(_)) {
            self.record(&item.attrs, &item.ident);
            for member in &item.items {
                match member {
                    TraitItem::Fn(m) => self.record(&m.attrs, &m.sig.ident),
                    TraitItem::Const(m) => self.record(&m.attrs, &m.ident),
                    TraitItem::Type(m) => self.record(&m.attrs, &m.ident),
                    _ => {}
                }
            }
        }
        visit::visit_item_trait(self, item);
    }

    fn visit_impl_item(&mut self, member: &'ast ImplItem) {
        match member {
            ImplItem::Fn(m) => self.record_public(&m.vis, &m.attrs, &m.sig.ident),
            ImplItem::Const(m) => self.record_public(&m.vis, &m.attrs, &m.ident),
            ImplItem::Type(m) => self.record_public(&m.vis, &m.attrs, &m.ident),
            _ => {}
        }
        visit::visit_impl_item(self, member);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Const(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::ExternCrate(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::Fn(i) => self.record_public(&i.vis, &i.attrs, &i.sig.ident),
            Item::Mod(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::Static(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::TraitAlias(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::Type(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::Union(i) => self.record_public(&i.vis, &i.attrs, &i.ident),
            Item::Use(i) => self.record_public(&i.vis, &i.attrs, "use"),
            Item::Macro(i) if i.attrs.iter().any(|a| contains(&a.meta, "macro_export")) => {
                self.record(&i.attrs, "exported macro");
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }
}

#[test]
fn public_attributes_follow_the_workspace_contract() {
    let root = inventory::workspace_root();
    let mut existing = BTreeSet::new();
    for dir in inventory::library_sources(&root) {
        let mut files = Vec::new();
        inventory::rust_sources(&dir, &mut files);
        for (path, text) in files {
            if !text.contains("deprecated") && !text.contains("non_exhaustive") {
                continue;
            }
            let relative = path.strip_prefix(&root).unwrap().to_str().unwrap();
            let mut found = PublicAttributes::default();
            found.visit_file(&syn::parse_file(&text).unwrap());
            if relative.starts_with("runlimit/") {
                assert!(
                    found.open_enums.is_empty(),
                    "{relative}: public non_exhaustive enums {:?}",
                    found.open_enums
                );
            }
            for name in found.deprecated {
                assert!(
                    existing.insert((relative.to_owned(), name.clone())),
                    "{relative}: repeated deprecated declaration {name}"
                );
            }
        }
    }
    let allowed = LEGACY
        .iter()
        .flat_map(|(path, names)| {
            names
                .iter()
                .map(|name| (path.to_string(), name.to_string()))
        })
        .collect();
    assert_eq!(
        existing, allowed,
        "new public deprecation or obsolete exemption"
    );
}

#[test]
fn attributes_distinguish_public_items_from_examples_and_private_helpers() {
    let file = syn::parse_quote! {
        /// `#[deprecated]` in rustdoc
        pub struct Plain;
        #[deprecated] fn internal() {}
        #[cfg_attr(feature="old", deprecated)] pub type Alias = u8;
        #[cfg_attr(unix, cfg_attr(feature="ext", non_exhaustive))] pub enum Decision { Deny }
        #[non_exhaustive] pub(crate) enum Private { A }
        pub trait Record { #[deprecated] fn old(&self); }
    };
    let mut found = PublicAttributes::default();
    found.visit_file(&file);
    assert_eq!(found.open_enums, ["Decision"]);
    assert_eq!(found.deprecated, ["Alias", "old"]);
}
