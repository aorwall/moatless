//! Only the identity crate builds an admin `ScopeContext`.
//!
//! `ScopeContext::admin`, `ScopeContext::new` with an `is_admin` that is not
//! the literal `false`, and a struct literal or assignment setting `is_admin`
//! to anything else, pass every scope check. A sandbox must never hold one,
//! so building one is confined the way `ScopeContext::system()` is by its
//! clippy fence.

use anyhow::Result;
use syn::visit::Visit;

use crate::workspace::Workspace;
use crate::{Violation, annotations};

pub const RULE: &str = "admin-fence";

/// The crates that may build one: the identity crate, which resolves a
/// person's role, and the crate that defines the type.
const OWNERS: &[&str] = &["moatless-identity", "moatless-types"];

#[derive(Default)]
struct AdminContexts {
    found: usize,
}

fn names(path: &syn::Path, last_two: [&str; 2]) -> bool {
    let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    segments.len() >= 2 && segments[segments.len() - 2..] == last_two
}

fn literal_false(expr: &syn::Expr) -> bool {
    matches!(
        expr,
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Bool(syn::LitBool { value: false, .. }),
            ..
        })
    )
}

impl<'ast> Visit<'ast> for AdminContexts {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*call.func {
            let admin = names(&p.path, ["ScopeContext", "admin"]);
            let new_admin = names(&p.path, ["ScopeContext", "new"])
                && call.args.iter().nth(1).is_some_and(|a| !literal_false(a));
            if admin || new_admin {
                self.found += 1;
                // Not `visit_expr_call`: its walk reaches `func`, which
                // `visit_expr_path` would count a second time.
                for arg in &call.args {
                    self.visit_expr(arg);
                }
                return;
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_path(&mut self, p: &'ast syn::ExprPath) {
        // `ScopeContext::admin` passed as a function value.
        if names(&p.path, ["ScopeContext", "admin"]) {
            self.found += 1;
        }
    }

    fn visit_expr_assign(&mut self, a: &'ast syn::ExprAssign) {
        let is_admin = matches!(
            &*a.left,
            syn::Expr::Field(f) if matches!(&f.member, syn::Member::Named(n) if n == "is_admin")
        );
        if is_admin && !literal_false(&a.right) {
            self.found += 1;
        }
        syn::visit::visit_expr_assign(self, a);
    }

    fn visit_expr_struct(&mut self, s: &'ast syn::ExprStruct) {
        let named = s
            .path
            .segments
            .last()
            .is_some_and(|l| l.ident == "ScopeContext");
        let admin = s.fields.iter().any(|f| {
            matches!(&f.member, syn::Member::Named(n) if n == "is_admin") && !literal_false(&f.expr)
        });
        if named && admin {
            self.found += 1;
        }
        syn::visit::visit_expr_struct(self, s);
    }
}

/// How many admin contexts `item` builds.
fn admin_contexts(item: &syn::Item) -> usize {
    let mut visitor = AdminContexts::default();
    visitor.visit_item(item);
    visitor.found
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let index = ws.role_index()?;
    Ok(index
        .records
        .iter()
        .filter(|r| !r.test && !OWNERS.contains(&r.package.as_str()))
        .filter(|r| !annotations::permits(r, RULE) && admin_contexts(&r.item) > 0)
        .map(|r| {
            Violation::at(
                RULE,
                format!("{} builds an admin ScopeContext", r.id),
                "an admin `ScopeContext` is built only in moatless-identity, from a person's role",
                r.location(),
            )
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    fn count(source: &str) -> usize {
        admin_contexts(&syn::parse_str(source).expect("item parses"))
    }

    #[test]
    fn an_admin_constructor_or_a_true_flag_is_an_admin_context() {
        assert_eq!(count("fn f() { ScopeContext::admin(\"u\"); }"), 1);
        assert_eq!(
            count("fn f() { moatless_types::ScopeContext::new(u, true); }"),
            1
        );
        assert_eq!(count("fn f(a: bool) { ScopeContext::new(u, a); }"), 1);
        assert_eq!(
            count("fn f() { let c = ScopeContext { user_id: u, is_admin: role == Admin }; }"),
            1
        );
        assert_eq!(count("fn f() { xs.map(ScopeContext::admin); }"), 1);
        assert_eq!(count("fn f() { ctx.is_admin = true; }"), 1);
    }

    #[test]
    fn a_literal_false_or_a_user_context_is_not() {
        assert_eq!(count("fn f() { ScopeContext::new(u, false); }"), 0);
        assert_eq!(count("fn f() { ScopeContext::user(u); }"), 0);
        assert_eq!(
            count("fn f() { ScopeContext { user_id: u, is_admin: false }; }"),
            0
        );
        assert_eq!(count("fn f() { Other::admin(u); }"), 0);
        assert_eq!(count("fn f() { ctx.is_admin = false; }"), 0);
    }

    #[test]
    fn only_the_identity_crate_may_build_one_outside_tests() {
        let mut f = Fixture::new();
        let source = "pub fn f() { ScopeContext::admin(\"u\"); }\n\
                      #[cfg(test)] mod tests { fn t() { ScopeContext::admin(\"u\"); } }";
        f.member("moatless-identity", "", source);
        f.member("moatless-server", "", source);
        let found = check(&f.load()).expect("check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].key.starts_with("moatless_server"), "{found:?}");
    }
}
