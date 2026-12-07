//! Every route and gRPC call a sandbox reaches has an entry in its route table.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result};
use syn::visit::Visit;

use crate::Violation;
use crate::workspace::Workspace;

pub const RULE: &str = "route-coverage";
const TABLE: &str = "crates/identity/src/auth/sandbox_routes.rs";
const GRPC_TABLE: &str = "crates/server/src/sandbox/grpc_server/calls.rs";
const OPENAPI: &str = "openapi-specs.json";
const PROTO: &str = "crates/sandbox-proto/proto/sandbox/v1/sandbox.proto";
/// The service whose calls a sandbox makes to the backend.
const GRPC_SERVICE: &str = "BackendSandboxService";
const PROXY_ROUTES: &[&str] = &[
    "crates/server/src/git_proxy/routes.rs",
    "crates/server/src/github_proxy/routes.rs",
    "crates/server/src/forgejo_proxy/routes.rs",
    "crates/server/src/service_proxy/routes.rs",
    "crates/server/src/model_gateway/routes.rs",
];

/// What the rule reads, gathered so [`judge`] can be driven by hand.
#[derive(Default)]
struct Inputs {
    /// `(METHOD, path)` for each operation in the merged OpenAPI document.
    openapi: Vec<(String, String)>,
    /// Each path a proxy registers.
    proxies: Vec<String>,
    /// Each call [`GRPC_SERVICE`] declares.
    calls: Vec<String>,
    /// `(method, path)` for each route-table entry; `*` is any method.
    table: Vec<(String, String)>,
    /// Path prefixes the table exempts.
    exempt: Vec<String>,
    /// Each call the gRPC table names.
    grpc_table: Vec<String>,
}

/// `path` with every parameter name dropped, so `{id}` matches `{task_id}`.
fn shape(path: &str) -> String {
    path.split('/')
        .map(|segment| match segment {
            s if s.starts_with("{*") => "{*}",
            s if s.starts_with('{') => "{}",
            s => s,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn judge(inputs: &Inputs) -> Vec<Violation> {
    let mut out = Vec::new();
    let entries: BTreeSet<(&str, String)> = inputs
        .table
        .iter()
        .map(|(method, path)| (method.as_str(), shape(path)))
        .collect();
    let mut seen = BTreeSet::new();
    for (method, path) in &inputs.table {
        if !seen.insert((method, shape(path))) {
            out.push(Violation::at(
                RULE,
                format!("{method} {path} has two entries"),
                format!("{method} {path} has two route-table entries; keep one"),
                TABLE,
            ));
        }
    }
    for (method, path) in &inputs.openapi {
        if inputs
            .exempt
            .iter()
            .any(|prefix| path.starts_with(prefix.as_str()))
        {
            continue;
        }
        let path_shape = shape(path);
        if !entries.contains(&(method.as_str(), path_shape.clone()))
            && !entries.contains(&("*", path_shape))
        {
            out.push(Violation::at(
                RULE,
                format!("{method} {path} has no entry"),
                format!(
                    "{method} {path} has no sandbox route entry; name its Operation in {TABLE}"
                ),
                OPENAPI,
            ));
        }
    }
    for path in &inputs.proxies {
        let path_shape = shape(path);
        if !entries.iter().any(|(_, entry)| *entry == path_shape) {
            out.push(Violation::at(
                RULE,
                format!("proxy {path} has no entry"),
                format!("the proxy route {path} has no sandbox route entry; name its Operation in {TABLE}"),
                TABLE,
            ));
        }
    }
    let calls: BTreeSet<&String> = inputs.calls.iter().collect();
    let named: BTreeSet<&String> = inputs.grpc_table.iter().collect();
    for call in calls.difference(&named) {
        out.push(Violation::at(
            RULE,
            format!("gRPC {call} has no entry"),
            format!("{GRPC_SERVICE}.{call} has no entry; name its Operation in {GRPC_TABLE}"),
            PROTO,
        ));
    }
    for call in named.difference(&calls) {
        out.push(Violation::at(
            RULE,
            format!("gRPC {call} is not a call"),
            format!("{GRPC_TABLE} names {call}, which {GRPC_SERVICE} does not declare"),
            GRPC_TABLE,
        ));
    }
    out.sort();
    out
}

/// The string literals that open each call to `func` in `item`'s initializer,
/// `const NAME: … = &[func("a", "b", …), …]`; `arity` literals per call. A
/// tuple element counts as a call with no `func`.
fn literal_rows(file: &syn::File, name: &str, arity: usize) -> Vec<Vec<String>> {
    let Some(expr) = file.items.iter().find_map(|item| match item {
        syn::Item::Const(c) if c.ident == name => Some(&*c.expr),
        _ => None,
    }) else {
        return Vec::new();
    };
    let expr = match expr {
        syn::Expr::Reference(r) => &*r.expr,
        other => other,
    };
    let syn::Expr::Array(array) = expr else {
        return Vec::new();
    };
    let literal = |e: &syn::Expr| match e {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => Some(s.value()),
        _ => None,
    };
    array
        .elems
        .iter()
        .filter_map(|element| {
            let args: Vec<&syn::Expr> = match element {
                syn::Expr::Call(call) => call.args.iter().collect(),
                syn::Expr::Tuple(tuple) => tuple.elems.iter().collect(),
                other => vec![other],
            };
            args.iter()
                .take(arity)
                .map(|a| literal(a))
                .collect::<Option<Vec<_>>>()
        })
        .collect()
}

/// The first literal argument of every `.route(…)` call in `file`.
fn registered(file: &syn::File) -> Vec<String> {
    #[derive(Default)]
    struct Routes(Vec<String>);
    impl<'ast> Visit<'ast> for Routes {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "route"
                && let Some(syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                })) = call.args.first()
            {
                self.0.push(s.value());
            }
            syn::visit::visit_expr_method_call(self, call);
        }
        fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}
    }
    let mut routes = Routes::default();
    routes.visit_file(file);
    routes.0
}

/// The calls `service` declares in `proto`.
fn calls(proto: &str, service: &str) -> Vec<String> {
    let Some(start) = proto.find(&format!("service {service} {{")) else {
        return Vec::new();
    };
    let body = &proto[start..];
    let body = &body[..body.find("\n}").unwrap_or(body.len())];
    body.lines()
        .filter_map(|line| line.trim().strip_prefix("rpc "))
        .filter_map(|rest| rest.split('(').next())
        .map(|name| name.trim().to_string())
        .collect()
}

fn parse(root: &Path, file: &str) -> Result<syn::File> {
    let text = std::fs::read_to_string(root.join(file)).with_context(|| format!("read {file}"))?;
    syn::parse_file(&text).with_context(|| format!("parse {file}"))
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let root = &ws.root;
    let openapi: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join(OPENAPI)).with_context(|| format!("read {OPENAPI}"))?,
    )?;
    let mut inputs = Inputs::default();
    if let Some(paths) = openapi["paths"].as_object() {
        for (path, item) in paths {
            for method in ["get", "post", "put", "patch", "delete"] {
                if item.get(method).is_some() {
                    inputs.openapi.push((method.to_uppercase(), path.clone()));
                }
            }
        }
    }
    for file in PROXY_ROUTES {
        inputs.proxies.extend(registered(&parse(root, file)?));
    }
    let proto =
        std::fs::read_to_string(root.join(PROTO)).with_context(|| format!("read {PROTO}"))?;
    inputs.calls = calls(&proto, GRPC_SERVICE);
    let table = parse(root, TABLE)?;
    inputs.table = literal_rows(&table, "ROUTES", 2)
        .into_iter()
        .map(|mut row| (row.remove(0), row.remove(0)))
        .collect();
    inputs.exempt = literal_rows(&table, "EXEMPT", 1)
        .into_iter()
        .flatten()
        .collect();
    inputs.grpc_table = literal_rows(&parse(root, GRPC_TABLE)?, "CALLS", 1)
        .into_iter()
        .flatten()
        .collect();
    anyhow::ensure!(
        !inputs.table.is_empty() && !inputs.grpc_table.is_empty() && !inputs.calls.is_empty(),
        "{RULE} read an empty route table, gRPC table or service; a file moved or changed shape"
    );
    Ok(judge(&inputs))
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    fn inputs() -> Inputs {
        Inputs {
            openapi: vec![
                (s("GET"), s("/api/v1/tasks/{task_id}")),
                (s("GET"), s("/api/artifact-data/{token}/records")),
            ],
            proxies: vec![s("/github/{*rest}")],
            calls: vec![s("PublishEvent")],
            table: vec![
                (s("GET"), s("/api/v1/tasks/{id}")),
                (s("*"), s("/github/{*rest}")),
            ],
            exempt: vec![s("/api/artifact-data/")],
            grpc_table: vec![s("PublishEvent")],
        }
    }

    #[test]
    fn a_covered_surface_passes_whatever_its_parameters_are_named() {
        assert!(judge(&inputs()).is_empty(), "{:?}", judge(&inputs()));
    }

    #[test]
    fn a_route_or_call_with_no_entry_is_named() {
        let mut gaps = inputs();
        gaps.openapi.push((s("POST"), s("/api/v1/tasks/{task_id}")));
        gaps.proxies.push(s("/proxy/{service}"));
        gaps.calls.push(s("GetCredentials"));
        gaps.grpc_table.push(s("Gone"));
        gaps.table.push((s("GET"), s("/api/v1/tasks/{task}")));
        let keys: Vec<String> = judge(&gaps).into_iter().map(|v| v.key).collect();
        assert_eq!(
            keys,
            [
                "GET /api/v1/tasks/{task} has two entries",
                "POST /api/v1/tasks/{task_id} has no entry",
                "gRPC GetCredentials has no entry",
                "gRPC Gone is not a call",
                "proxy /proxy/{service} has no entry",
            ]
        );
    }

    #[test]
    fn the_tables_are_read_from_their_literal_rows() {
        let file = syn::parse_file(
            r#"
            const ROUTES: &[Route] = &[route("GET", "/a", Task), route("*", "/b/{*rest}", Op(X))];
            pub const EXEMPT: &[&str] = &["/c/"];
            const CALLS: &[(&str, Operation)] = &[("PublishEvent", DRIVE)];
            fn r() { Router::new().route("/d/{x}", get(h)); }
            "#,
        )
        .expect("parse");
        assert_eq!(
            literal_rows(&file, "ROUTES", 2),
            [vec![s("GET"), s("/a")], vec![s("*"), s("/b/{*rest}")]]
        );
        assert_eq!(literal_rows(&file, "EXEMPT", 1), [vec![s("/c/")]]);
        assert_eq!(literal_rows(&file, "CALLS", 1), [vec![s("PublishEvent")]]);
        assert_eq!(registered(&file), [s("/d/{x}")]);
        assert_eq!(
            calls(
                "service Other {\n  rpc A(X) returns (Y);\n}\nservice BackendSandboxService {\n  rpc B(X) returns (Y);\n  rpc C(stream X) returns (Y);\n}\n",
                GRPC_SERVICE
            ),
            [s("B"), s("C")]
        );
    }
}
