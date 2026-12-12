//! Only `WorkspaceId`'s own `impl` spells the `ws_` id prefix: building an id
//! with `format!("ws_…")` or guessing one with `starts_with("ws_")` elsewhere
//! is how a Workspace name ends up where an id goes.

use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use syn::visit::Visit;

use crate::source_index::Record;
use crate::workspace::Workspace;
use crate::{Violation, annotations};

pub const RULE: &str = "workspace-id-prefix";

const PREFIX: &str = "ws_";
const OWNER: &str = "WorkspaceId";

/// Lines in one item that build or test for the prefix.
#[derive(Default)]
struct Spellings(Vec<usize>);

impl Spellings {
    fn literal_has_prefix(expr: &syn::Expr) -> bool {
        matches!(expr, syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) if s.value().starts_with(PREFIX))
    }
}

impl<'ast> Visit<'ast> for Spellings {
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        if m.path.segments.last().is_some_and(|s| s.ident == "format")
            && let Some(proc_macro2::TokenTree::Literal(first)) =
                m.tokens.clone().into_iter().next()
            && let Ok(s) = syn::parse2::<syn::LitStr>(proc_macro2::TokenTree::Literal(first).into())
            && s.value().starts_with(PREFIX)
        {
            self.0.push(s.span().start().line);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if matches!(
            call.method.to_string().as_str(),
            "starts_with" | "strip_prefix"
        ) && call.args.first().is_some_and(Self::literal_has_prefix)
        {
            self.0.push(call.method.span().start().line);
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}
}

fn is_owner(item: &syn::Item) -> bool {
    matches!(item, syn::Item::Impl(imp)
        if imp.trait_.is_none()
            && matches!(&*imp.self_ty, syn::Type::Path(ty) if ty.path.is_ident(OWNER)))
}

fn spellings(r: &Record) -> Vec<usize> {
    let mut found = Spellings::default();
    found.visit_item(&r.item);
    found.0
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let index = ws.role_index()?;
    let mut found: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for r in index
        .records
        .iter()
        .filter(|r| !r.test && !is_owner(&r.item) && !annotations::permits(r, RULE))
    {
        for line in spellings(r) {
            found
                .entry(&r.module)
                .or_default()
                .insert(format!("{}:{line}", r.file));
        }
    }
    Ok(found
        .into_iter()
        .map(|(module, locations)| Violation {
            rule: RULE,
            key: format!("{module} spells the workspace id prefix"),
            message: format!(
                "{module} builds or tests for `{PREFIX}`; use `WorkspaceId::declared` or resolve a `WorkspaceRef`"
            ),
            locations: locations.into_iter().collect(),
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    const TYPES: &str = "pub struct WorkspaceId(String); \
        impl WorkspaceId { pub fn declared(key: &str) -> Self { Self(format!(\"ws_{key}\")) } }";

    #[test]
    fn building_or_guessing_the_prefix_is_flagged_once_per_module() {
        let mut f = Fixture::new();
        f.member("types", "", TYPES);
        f.member(
            "app",
            "",
            "pub fn a(k: &str) -> String { format!(\"ws_{k}\") } \
             pub fn b(s: &str) -> bool { s.starts_with(\"ws_\") } \
             pub fn c(s: &str) -> bool { s.starts_with(\"repo_\") || format!(\"{s}ws_\").is_empty() }",
        );
        let found = check(&f.load()).expect("check");
        let keys: Vec<&str> = found.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, ["app spells the workspace id prefix"], "{found:?}");
        assert_eq!(
            found[0].locations.len(),
            1,
            "one line in the fixture: {found:?}"
        );
    }

    #[test]
    fn the_owner_impl_and_tests_are_excused() {
        let mut f = Fixture::new();
        f.member("types", "", TYPES);
        f.member(
            "app",
            "",
            "#[cfg(test)] mod tests { fn t(s: &str) -> bool { s.starts_with(\"ws_\") } }",
        );
        assert!(check(&f.load()).expect("check").is_empty());
    }
}
