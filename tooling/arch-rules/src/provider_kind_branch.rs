//! Only the source-control drivers and `server::compose` branch on a
//! `SourceControlProviderKind`, so a new provider needs no edit elsewhere.
//!
//! A branch is a `match` arm, `if let` or `==`/`!=` operand naming a variant,
//! through the type or a `use ... as X` alias. The enum comes from a macro, so
//! it is found by name; a `matches!` body is unparsed tokens and is not read.
//! An `arch-allow` on an item, or on one `impl` method, excuses it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use syn::visit::Visit;

use crate::source_index::{Record, test_only};
use crate::workspace::Workspace;
use crate::{Violation, annotations};

pub const RULE: &str = "provider-kind-branch";

const KIND: &str = "SourceControlProviderKind";

/// Whether `file` may branch on the kind: the drivers, the composition module,
/// the file declaring the kind, and test sources.
fn exempt(file: &str) -> bool {
    file.starts_with("crates/source-control")
        || file.starts_with("crates/server/src/compose/")
        || file == "crates/server/src/compose.rs"
        || file == "crates/types/src/source_control.rs"
        || file.ends_with("_tests.rs")
        || file.split('/').any(|part| part == "tests")
}

/// Branch sites in one item, as line numbers.
struct Branches<'a> {
    aliases: &'a BTreeSet<String>,
    lines: Vec<usize>,
}

impl Branches<'_> {
    fn names_kind(&self, path: &syn::Path) -> bool {
        let segments: Vec<_> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        segments.len() >= 2
            && segments
                .get(segments.len() - 2)
                .is_some_and(|s| s == KIND || self.aliases.contains(s))
    }
}

/// Every kind-naming path inside what it visits.
struct Paths<'a, 'b>(&'a mut Branches<'b>);
impl<'ast> Visit<'ast> for Paths<'_, '_> {
    fn visit_path(&mut self, p: &'ast syn::Path) {
        if self.0.names_kind(p) {
            self.0
                .lines
                .push(proc_macro2::Span::start(&p.segments[0].ident.span()).line);
        }
        syn::visit::visit_path(self, p);
    }
    fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
    fn visit_expr_block(&mut self, _: &'ast syn::ExprBlock) {}
}

impl<'ast> Visit<'ast> for Branches<'_> {
    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        Paths(self).visit_pat(&arm.pat);
        syn::visit::visit_arm(self, arm);
    }
    fn visit_expr_let(&mut self, e: &'ast syn::ExprLet) {
        Paths(self).visit_pat(&e.pat);
        syn::visit::visit_expr_let(self, e);
    }
    fn visit_expr_binary(&mut self, e: &'ast syn::ExprBinary) {
        if matches!(e.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            Paths(self).visit_expr(&e.left);
            Paths(self).visit_expr(&e.right);
        }
        syn::visit::visit_expr_binary(self, e);
    }
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if !test_only(&f.attrs) && !annotations::excuses(&f.attrs, RULE) {
            syn::visit::visit_impl_item_fn(self, f);
        }
    }
    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        if !test_only(&f.attrs) {
            syn::visit::visit_item_fn(self, f);
        }
    }
    fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}
}

/// Names `use ... SourceControlProviderKind as X` introduces inside `item`.
fn renames(item: &syn::Item) -> BTreeSet<String> {
    struct Local(BTreeSet<String>);
    impl<'ast> Visit<'ast> for Local {
        fn visit_use_rename(&mut self, u: &'ast syn::UseRename) {
            if u.ident == KIND {
                self.0.insert(u.rename.to_string());
            }
        }
    }
    let mut local = Local(BTreeSet::new());
    local.visit_item(item);
    local.0
}

/// Lines in `r` that branch on the kind, given the aliases its module imports.
fn branch_lines(r: &Record, module_aliases: &BTreeSet<String>) -> Vec<usize> {
    let mut aliases = renames(&r.item);
    aliases.extend(module_aliases.iter().cloned());
    let mut found = Branches {
        aliases: &aliases,
        lines: Vec::new(),
    };
    found.visit_item(&r.item);
    let mut lines = found.lines;
    lines.sort_unstable();
    lines.dedup();
    lines
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let index = ws.role_index()?;
    let mut by_module: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for r in index
        .records
        .iter()
        .filter(|r| matches!(r.item, syn::Item::Use(_)))
    {
        by_module
            .entry(&r.module)
            .or_default()
            .extend(renames(&r.item));
    }
    let none = BTreeSet::new();
    let mut out = Vec::new();
    for r in index.records.iter().filter(|r| !r.test && !exempt(&r.file)) {
        if matches!(r.item, syn::Item::Use(_)) || annotations::permits(r, RULE) {
            continue;
        }
        let lines = branch_lines(r, by_module.get(r.module.as_str()).unwrap_or(&none));
        if lines.is_empty() {
            continue;
        }
        out.push(Violation {
            rule: RULE,
            key: format!("{} branches on the source control provider kind", r.id),
            message: "ask the source control driver rather than branching on the kind".into(),
            locations: lines.iter().map(|l| format!("{}:{l}", r.file)).collect(),
        });
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    fn found(source: &str) -> Vec<Violation> {
        let mut f = Fixture::new();
        f.member("sample", "", source);
        check(&f.load()).expect("check")
    }

    #[test]
    fn a_match_arm_is_flagged() {
        let v = found(
            "pub fn f(k: Kind) -> u8 { match k { SourceControlProviderKind::Github => 1, _ => 0 } }",
        );
        assert_eq!(v.len(), 1, "{v:?}");
    }

    #[test]
    fn equality_and_inequality_are_flagged() {
        let v = found(
            "pub fn f(k: Kind) -> bool { k == SourceControlProviderKind::Github }
             pub fn g(k: Option<Kind>) -> bool { k != Some(moatless_types::source_control::SourceControlProviderKind::Gitlab) }",
        );
        assert_eq!(v.len(), 2, "{v:?}");
    }

    #[test]
    fn an_alias_is_flagged_at_file_and_function_scope() {
        let v = found(
            "use x::SourceControlProviderKind as GitHostProvider;
             pub fn f(k: Kind) -> bool { k == GitHostProvider::Github }
             pub fn g(k: Kind) -> bool { use y::SourceControlProviderKind as Host; k != Host::Forgejo }",
        );
        assert_eq!(v.len(), 2, "{v:?}");
    }

    #[test]
    fn construction_and_other_enums_are_not_branching() {
        let v = found(
            "pub fn f() -> Kind { SourceControlProviderKind::Github }
             pub fn g(k: Other) -> bool { k == Other::Github }",
        );
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn a_test_module_is_allowed() {
        let v = found(
            "#[cfg(test)] mod tests { fn f(k: Kind) -> bool { k == SourceControlProviderKind::Github } }
             #[cfg(test)] fn g(k: Kind) -> bool { k == SourceControlProviderKind::Github }",
        );
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn an_exception_on_one_method_excuses_only_that_method() {
        let v = found(
            "impl S {
                 /// arch-allow(provider-kind-branch): GitHub only until the driver serves it.
                 fn f(k: Kind) -> bool { k == SourceControlProviderKind::Github }
                 fn g(k: Kind) -> bool { k == SourceControlProviderKind::Github }
             }",
        );
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].locations.len(), 1, "{v:?}");
    }

    #[test]
    fn drivers_compose_the_kind_owner_and_tests_are_exempt() {
        assert!(exempt("crates/source-control/src/lib.rs"));
        assert!(exempt("crates/source-control-github/src/api.rs"));
        assert!(exempt("crates/server/src/compose/source_control.rs"));
        assert!(exempt("crates/types/src/source_control.rs"));
        assert!(exempt("crates/server/src/thing_tests.rs"));
        assert!(exempt("crates/server/tests/thing.rs"));
        assert!(!exempt("crates/server/src/git_proxy/service.rs"));
        assert!(!exempt("crates/types/src/pull_request_key.rs"));
    }
}
