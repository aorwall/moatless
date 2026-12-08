//! Only `TaskCreationService::create` and the startup backfill write a Task's
//! stored access: a gate trusts `tasks.access` as compiled when the Task was
//! created, which a second writer could widen.

use crate::workspace::Workspace;
use crate::{Violation, annotations, sql};
use anyhow::Result;
use syn::visit::Visit;

pub const RULE: &str = "access-column-owner";
/// The module holding the one statement that writes the stored access.
const OWNER: &str = "moatless_tasks::task::stored_access_dao";
/// The modules that may call `store_access`: the backfill, the store's
/// delegating method, and the creation path.
const CALLERS: &[&str] = &[
    "moatless_tasks::task::access",
    "moatless_tasks::task::dao",
    "moatless_tasks::task::creation",
];

/// True iff `sql` writes `tasks` naming its `access` column.
fn writes_access(sql: &str) -> bool {
    let names_column = || {
        sql::uncomment(sql)
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| word.eq_ignore_ascii_case("access"))
    };
    sql::tables(sql).contains(&("tasks".to_string(), true)) && names_column()
}

#[derive(Default)]
struct Calls {
    found: bool,
}

impl<'ast> Visit<'ast> for Calls {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.found |= call.method == "store_access";
        syn::visit::visit_expr_method_call(self, call);
    }
    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        self.found |= path
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "store_access");
        syn::visit::visit_expr_path(self, path);
    }
    fn visit_item_mod(&mut self, _: &'ast syn::ItemMod) {}
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let mut out = Vec::new();
    for r in &ws.index()?.records {
        if r.test || annotations::permits(r, RULE) {
            continue;
        }
        if r.module != OWNER && sql::literals(&r.item).iter().any(|l| writes_access(l)) {
            out.push(Violation::at(
                RULE,
                format!("{} -> sql", r.id),
                format!("{} writes a Task's stored access outside {OWNER}", r.module),
                r.location(),
            ));
        }
        let mut calls = Calls::default();
        calls.visit_item(&r.item);
        if calls.found && !CALLERS.contains(&r.module.as_str()) {
            out.push(Violation::at(
                RULE,
                format!("{} -> store_access", r.id),
                format!(
                    "{} calls store_access; only task creation and the backfill store a Task's access",
                    r.module
                ),
                r.location(),
            ));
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
    fn only_the_access_module_writes_the_stored_access_and_only_creation_stores_it() {
        let mut f = Fixture::new();
        f.member("moatless-tasks", "", "pub mod task;\n");
        f.write(
            "moatless-tasks/src/task.rs",
            "pub mod access;\npub mod creation;\npub mod patch;\npub mod stored_access_dao;\n",
        );
        f.write(
            "moatless-tasks/src/task/stored_access_dao.rs",
            r#"pub const W: &str = "UPDATE tasks SET access = $2 WHERE task_id = $1";
pub fn store_access() {}"#,
        );
        f.write(
            "moatless-tasks/src/task/creation.rs",
            "pub fn create() { super::stored_access_dao::store_access(); }",
        );
        f.write(
            "moatless-tasks/src/task/patch.rs",
            r#"pub const P: &str = "UPDATE tasks SET access = NULL WHERE task_id = $1";
pub const N: &str = "UPDATE tasks SET name = $2 WHERE task_id = $1";
pub const R: &str = "SELECT access FROM tasks WHERE task_id = $1";
pub fn widen() { super::stored_access_dao::store_access(); }"#,
        );
        let found = check(&f.load()).expect("check");
        let keys: Vec<_> = found.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(found.len(), 2, "{keys:?}");
        assert!(keys.iter().any(|k| k.ends_with("P -> sql")), "{keys:?}");
        assert!(
            keys.iter().any(|k| k.ends_with("widen -> store_access")),
            "{keys:?}"
        );
    }
}
