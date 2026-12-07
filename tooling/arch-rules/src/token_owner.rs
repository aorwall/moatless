//! Only `SandboxCallers` verifies a sandbox's task token.

use anyhow::Result;

use crate::workspace::Workspace;
use crate::{Violation, annotations};

pub const RULE: &str = "token-owner";
const OWNER: &str = "moatless_backend::proxy::caller";

fn verifies(path: &str) -> bool {
    path.strip_prefix("moatless_core::sandbox_jwt::")
        .is_some_and(|name| {
            matches!(
                name,
                "verify_user_auth_token" | "verify_bootstrap_or_user_token" | "check_generation"
            )
        })
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let index = ws.role_index()?;
    let mut out = Vec::new();
    for r in index.records.iter().filter(|r| !r.test) {
        if r.module == OWNER || annotations::permits(r, RULE) || matches!(r.item, syn::Item::Use(_))
        {
            continue;
        }
        for path in &r.references {
            let resolved = index.resolve(r, path).unwrap_or_else(|| path.join("::"));
            if verifies(&resolved) {
                out.push(Violation::at(
                    RULE,
                    format!("{} -> {resolved}", r.id),
                    format!(
                        "{} verifies a task token; take the caller from `SandboxCallers`",
                        r.module
                    ),
                    r.location(),
                ));
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    #[test]
    fn only_the_caller_module_verifies_a_task_token() {
        let mut f = Fixture::new();
        f.member(
            "moatless-core",
            "",
            "pub mod sandbox_jwt {
                 pub fn verify_user_auth_token() {}
                 pub fn check_generation() {}
                 pub fn generate_user_auth_token() {}
             }",
        );
        f.member(
            "moatless-backend",
            "moatless-core = { path = '../moatless-core' }",
            "pub mod proxy { pub mod caller {
                 pub fn authenticate() { moatless_core::sandbox_jwt::verify_user_auth_token(); }
             } }
             pub mod grpc {
                 use moatless_core::sandbox_jwt as jwt;
                 pub fn authorize() { jwt::check_generation(); }
                 pub fn mint() { jwt::generate_user_auth_token(); }
                 #[cfg(test)]
                 mod tests { fn t() { moatless_core::sandbox_jwt::verify_user_auth_token(); } }
             }",
        );
        let found = check(&f.load()).expect("check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].key.contains("check_generation"), "{found:?}");
    }
}
