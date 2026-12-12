//! A Task's Sandbox is read through `Task::sandbox_id()`, never by hand.
//!
//! Each hand-written fallback from the `sandbox_id` field picks its own
//! default, and one that falls back to a caller's id instead of the Task's
//! names a Sandbox the Task is not in. The owner is the `sandbox_id` method of
//! an inherent `impl Task`.

use crate::Violation;
use crate::source_index::Record;
use crate::workspace::Workspace;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use syn::visit::Visit;

pub const RULE: &str = "sandbox-id-fallback";

const FALLBACKS: &[&str] = &["unwrap_or", "unwrap_or_else"];
const ADAPTERS: &[&str] = &["as_deref", "as_ref", "clone", "cloned"];

/// Whether `expr`, past any `as_deref()`-style adapters, reads a `sandbox_id`
/// field.
fn reads_sandbox_id_field(mut expr: &syn::Expr) -> bool {
    loop {
        match expr {
            syn::Expr::MethodCall(call)
                if call.args.is_empty() && ADAPTERS.iter().any(|a| call.method == a) =>
            {
                expr = &call.receiver;
            }
            syn::Expr::Field(field) => {
                return matches!(&field.member, syn::Member::Named(n) if n == "sandbox_id");
            }
            _ => return false,
        }
    }
}

/// The lines of every hand-written fallback in an item, skipping the owner.
#[derive(Default)]
struct Fallbacks(Vec<usize>);
impl<'ast> Visit<'ast> for Fallbacks {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if FALLBACKS.iter().any(|f| call.method == f) && reads_sandbox_id_field(&call.receiver) {
            self.0.push(call.method.span().start().line);
        }
        syn::visit::visit_expr_method_call(self, call);
    }
    fn visit_item_impl(&mut self, imp: &'ast syn::ItemImpl) {
        let owner = imp.trait_.is_none()
            && matches!(&*imp.self_ty, syn::Type::Path(ty) if ty.path.is_ident("Task"));
        for item in &imp.items {
            match item {
                syn::ImplItem::Fn(f) if owner && f.sig.ident == "sandbox_id" => {}
                _ => self.visit_impl_item(item),
            }
        }
    }
    fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}
}

fn judge(found: Vec<(String, String, usize)>) -> Vec<Violation> {
    let mut by_module: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (module, file, line) in found {
        by_module
            .entry(module)
            .or_default()
            .insert(format!("{file}:{line}"));
    }
    by_module
        .into_iter()
        .map(|(module, locations)| Violation {
            rule: RULE,
            key: format!("{module} falls back from sandbox_id"),
            message: format!(
                "{module} falls back from a `sandbox_id` field by hand; call `Task::sandbox_id()`"
            ),
            locations: locations.into_iter().collect(),
        })
        .collect()
}

fn fallbacks(r: &Record) -> Vec<(String, String, usize)> {
    let mut found = Fallbacks::default();
    found.visit_item(&r.item);
    found
        .0
        .into_iter()
        .map(|line| (r.module.clone(), r.file.clone(), line))
        .collect()
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let index = ws.role_index()?;
    let found = index
        .records
        .iter()
        .filter(|r| !r.test)
        .flat_map(fallbacks)
        .collect();
    Ok(judge(found))
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    const TASK: &str = "pub struct Task { pub task_id: String, pub sandbox_id: Option<String> } \
        impl Task { pub fn sandbox_id(&self) -> &str { \
        self.sandbox_id.as_deref().unwrap_or(&self.task_id) } }";

    #[test]
    fn a_hand_written_fallback_is_flagged_once_per_module() {
        let mut f = Fixture::new();
        f.member("types", "", TASK);
        f.member(
            "app",
            "",
            "pub struct Task { pub task_id: String, pub sandbox_id: Option<String> }\n\
             pub fn a(t: &Task, id: &str) -> &str { t.sandbox_id.as_deref().unwrap_or(id) }\n\
             pub fn b(t: Task) -> String { t.sandbox_id.unwrap_or_else(|| t.task_id) }\n\
             pub fn c(t: &Task) -> String { t.sandbox_id.clone().unwrap_or_default() }",
        );
        let found = check(&f.load()).expect("check");
        let keys: Vec<_> = found.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, ["app falls back from sandbox_id"], "{found:?}");
        assert_eq!(found[0].locations.len(), 2, "{found:?}");
    }

    #[test]
    fn the_owner_and_tests_are_excused() {
        let mut f = Fixture::new();
        f.member(
            "types",
            "",
            &format!(
                "{TASK} #[cfg(test)] mod tests {{ fn t(t: &super::Task) {{ \
                 let _ = t.sandbox_id.as_deref().unwrap_or(\"x\"); }} }}"
            ),
        );
        let found = check(&f.load()).expect("check");
        assert!(found.is_empty(), "{found:?}");
    }
}
