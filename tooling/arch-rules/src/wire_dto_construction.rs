//! Only the wire edge builds an api-schemas `*Request`.
//!
//! A request DTO is every field optional and re-validated by whoever takes it,
//! so server code that fills one in skips the type that would have refused a
//! missing field at compile time: an approval built `agentProfile: None` and
//! failed at runtime. Server code builds the domain type the handler parses
//! the DTO into, such as `moatless_tasks::task::service::CreateTask`.

use anyhow::Result;
use syn::visit::Visit;

use crate::source_index::{Record, attrs, test_only};
use crate::workspace::Workspace;
use crate::{Violation, annotations};

pub const RULE: &str = "wire-dto-construction";

const SCHEMAS: &str = "moatless_api_schemas::";

/// The crates that speak the wire: its definitions, and the clients that send
/// it.
const WIRE_PACKAGES: &[&str] = &[
    "moatless-api-schemas",
    "moatless-api-client",
    "moatless-cli",
];

/// The types an item builds with a struct literal or `T::default()`, as
/// written.
#[derive(Default)]
struct Constructions {
    paths: Vec<Vec<String>>,
}

fn segments(path: &syn::Path) -> Vec<String> {
    path.segments.iter().map(|s| s.ident.to_string()).collect()
}

impl<'ast> Visit<'ast> for Constructions {
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if !test_only(&f.attrs) {
            syn::visit::visit_impl_item_fn(self, f);
        }
    }

    fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}

    fn visit_expr_struct(&mut self, s: &'ast syn::ExprStruct) {
        self.paths.push(segments(&s.path));
        syn::visit::visit_expr_struct(self, s);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*call.func
            && call.args.is_empty()
        {
            let path = segments(&p.path);
            if path.len() >= 2 && path.last().is_some_and(|last| last == "default") {
                self.paths.push(path[..path.len() - 1].to_vec());
            }
        }
        syn::visit::visit_expr_call(self, call);
    }
}

/// Whether `resolved` names an api-schemas request type.
fn is_wire_request(resolved: &str) -> bool {
    resolved.starts_with(SCHEMAS)
        && resolved
            .rsplit("::")
            .next()
            .is_some_and(|name| name.ends_with("Request"))
}

/// Whether `record` sits where building a wire request is the point: a wire
/// crate, an HTTP handler (a handler file, or a `#[utoipa::path]` function),
/// or a test.
fn at_the_edge(record: &Record) -> bool {
    record.test
        || WIRE_PACKAGES.contains(&record.package.as_str())
        || record.file.ends_with("handlers.rs")
        || record.file.contains("/handlers/")
        || attrs(&record.item).iter().any(|a| {
            let path = segments(a.path());
            path == ["utoipa", "path"]
        })
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let index = ws.role_index()?;
    let mut out = Vec::new();
    for r in &index.records {
        if at_the_edge(r) || annotations::permits(r, RULE) {
            continue;
        }
        let mut found = Constructions::default();
        found.visit_item(&r.item);
        let mut built: Vec<String> = found
            .paths
            .iter()
            .filter_map(|p| index.resolve(r, p))
            .filter(|resolved| is_wire_request(resolved))
            .collect();
        built.sort();
        built.dedup();
        for resolved in built {
            let name = resolved.rsplit("::").next().unwrap_or(&resolved);
            out.push(Violation::at(
                RULE,
                format!("{} builds {name}", r.id),
                "build the domain type the handler parses this request into, not the wire DTO",
                r.location(),
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    const SCHEMAS_CRATE: &str = "pub mod task { #[derive(Default)] pub struct CreateTaskRequest { pub name: Option<String> } \
                                 #[derive(Default)] pub struct TaskResponse; }";
    const DEPENDS: &str = "moatless-api-schemas = { path = '../moatless-api-schemas' }";

    fn keys(f: &Fixture) -> Vec<String> {
        check(&f.load())
            .expect("check")
            .into_iter()
            .map(|v| v.key)
            .collect()
    }

    #[test]
    fn a_literal_or_default_request_in_server_code_is_found() {
        let mut f = Fixture::new();
        f.member("moatless-api-schemas", "", SCHEMAS_CRATE);
        f.member(
            "server",
            DEPENDS,
            "use moatless_api_schemas::task::CreateTaskRequest; \
             pub fn a() -> CreateTaskRequest { CreateTaskRequest { name: None } } \
             pub fn b() -> CreateTaskRequest { moatless_api_schemas::task::CreateTaskRequest::default() } \
             pub fn c() -> moatless_api_schemas::task::TaskResponse { moatless_api_schemas::task::TaskResponse::default() }",
        );
        let found = keys(&f);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found
                .iter()
                .all(|k| k.ends_with("builds CreateTaskRequest"))
        );
    }

    #[test]
    fn a_handler_a_client_or_a_test_may_build_one() {
        let mut f = Fixture::new();
        f.member("moatless-api-schemas", "", SCHEMAS_CRATE);
        f.member(
            "moatless-cli",
            DEPENDS,
            "pub fn a() -> moatless_api_schemas::task::CreateTaskRequest { Default::default() } \
             pub fn b() -> moatless_api_schemas::task::CreateTaskRequest { moatless_api_schemas::task::CreateTaskRequest { name: None } }",
        );
        f.member(
            "server",
            DEPENDS,
            "mod handlers; \
             #[utoipa::path(post, path = \"/x\")] pub fn routed() -> moatless_api_schemas::task::CreateTaskRequest { moatless_api_schemas::task::CreateTaskRequest { name: None } } \
             #[cfg(test)] mod tests { fn t() { let _ = moatless_api_schemas::task::CreateTaskRequest::default(); } }",
        );
        f.write(
            "server/src/handlers.rs",
            "pub fn h() -> moatless_api_schemas::task::CreateTaskRequest { moatless_api_schemas::task::CreateTaskRequest { name: None } }",
        );
        assert_eq!(keys(&f), Vec::<String>::new());
    }
}
