//! Production SQL takes a status, state, kind or type value from its
//! `string_enum!` rather than re-spelling it as a literal.
//!
//! A literal is tied to no enum: a renamed or added variant compiles while the
//! statement silently matches nothing. Bind `Enum::X.as_str()` or a set's
//! `*_WIRE` array as `= ANY($n)`, or spell a set's `*_SQL_LIST` into the text
//! where a partial index needs the literal in the plan.

use crate::sql::pattern;
use crate::workspace::Workspace;
use crate::{Violation, annotations, sql};
use anyhow::Result;
use proc_macro2::{TokenStream, TokenTree};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

pub const RULE: &str = "status-literal-owner";

/// The wire values `string_enum!` and `string_enum_mapping!` declare: each
/// string literal after a `=>` or a `|`.
fn enum_values(source: &str) -> BTreeSet<String> {
    struct Values(BTreeSet<String>);
    impl<'ast> syn::visit::Visit<'ast> for Values {
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            let name = m.path.segments.last().map(|s| s.ident.to_string());
            if matches!(name.as_deref(), Some("string_enum" | "string_enum_mapping")) {
                after_arrow(&m.tokens, &mut self.0);
            }
        }
    }
    fn after_arrow(stream: &TokenStream, out: &mut BTreeSet<String>) {
        let mut previous: Option<char> = None;
        for token in stream.clone() {
            match &token {
                TokenTree::Group(g) => after_arrow(&g.stream(), out),
                TokenTree::Literal(l) if matches!(previous, Some('>' | '|')) => {
                    if let Ok(l) = syn::parse_str::<syn::LitStr>(&l.to_string()) {
                        out.insert(l.value());
                    }
                }
                _ => {}
            }
            previous = match token {
                TokenTree::Punct(p) => Some(p.as_char()),
                _ => None,
            };
        }
    }
    let Ok(file) = syn::parse_file(source) else {
        return BTreeSet::new();
    };
    let mut found = Values(BTreeSet::new());
    syn::visit::Visit::visit_file(&mut found, &file);
    found.0
}

/// The enum-backed columns one SQL literal compares to a quoted value: `col =
/// 'v'`, `col <> 'v'` or `col [NOT] IN ('v', ...)`, where the column's name
/// ends in `status`, `state`, `kind` or `type` and a value is in `values`.
fn compared_columns(literal: &str, values: &BTreeSet<String>) -> Vec<String> {
    static COMPARISON: OnceLock<Regex> = OnceLock::new();
    let sql = sql::uncomment(literal);
    let mut found = Vec::new();
    for c in pattern(
        &COMPARISON,
        r"(?i)\b(?:[a-z_][a-z0-9_]*\.)?([a-z_]*(?:status|state|kind|type))\s*(?:=|<>|!=)\s*'([a-z0-9_.]+)'|\b(?:[a-z_][a-z0-9_]*\.)?([a-z_]*(?:status|state|kind|type))\s+(?:not\s+)?in\s*\(\s*('[^)]*)\)",
    )
    .captures_iter(&sql)
    {
        let (column, listed) = match (c.get(1), c.get(2), c.get(3), c.get(4)) {
            (Some(column), Some(value), _, _) => (column, vec![value.as_str()]),
            (_, _, Some(column), Some(list)) => (
                column,
                list.as_str()
                    .split(',')
                    .map(|v| v.trim().trim_matches('\''))
                    .collect(),
            ),
            _ => continue,
        };
        if listed.iter().any(|v| values.contains(*v)) {
            found.push(column.as_str().to_lowercase());
        }
    }
    found
}

/// One violation per scope and column, keyed with its count so a new literal
/// in an already-baselined method is still reported.
fn judge(
    id: &str,
    file: &str,
    scopes: Vec<(Option<String>, usize, Vec<String>)>,
    values: &BTreeSet<String>,
) -> Vec<Violation> {
    let mut out = Vec::new();
    for (method, line, literals) in scopes {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for column in literals.iter().flat_map(|l| compared_columns(l, values)) {
            *counts.entry(column).or_default() += 1;
        }
        let scope = method.map_or_else(|| id.to_string(), |m| format!("{id}::{m}"));
        for (column, count) in counts {
            out.push(Violation::at(
                RULE,
                format!("{scope} compares {column} to a literal x{count}"),
                format!("{scope} compares `{column}` to a quoted enum value; bind it from its `string_enum!` (`as_str()`, a `*_WIRE` set) so a renamed variant cannot leave the SQL matching nothing"),
                format!("{file}:{line}"),
            ));
        }
    }
    out
}

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let mut values = BTreeSet::new();
    for member in ws.members() {
        for (_, source) in ws.sources(member)? {
            if source.contains("string_enum") {
                values.extend(enum_values(&source));
            }
        }
    }
    let mut out = Vec::new();
    for r in &ws.index()?.records {
        if r.test
            || r.file.ends_with("_tests.rs")
            || r.file.ends_with("test_support.rs")
            || !r.file.starts_with("crates/")
            || r.file.contains("/tests/")
            || annotations::permits(r, RULE)
        {
            continue;
        }
        out.extend(judge(&r.id, &r.file, sql::scopes(&r.item), &values));
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;

    fn values() -> BTreeSet<String> {
        enum_values(
            "crate::string_enum!(\n    /// Doc \"quoted\".\n    TurnStatus [Hash] {\n        Active => \"active\",\n        Error => \"error\" | \"fatal\",\n    }\n);\nstring_enum_mapping!(Kind { Created => \"created_by\" });\nconst NOT: &str = \"pending\";",
        )
    }

    #[test]
    fn enum_values_are_the_wire_strings_and_aliases_only() {
        assert_eq!(
            values(),
            BTreeSet::from(["active", "error", "fatal", "created_by"].map(String::from))
        );
    }

    #[test]
    fn a_quoted_enum_value_compared_to_a_kind_column_is_found() {
        let v = values();
        assert_eq!(
            compared_columns("WHERE tt.status = 'active'", &v),
            ["status"]
        );
        assert_eq!(
            compared_columns("WHERE r.relation_type <> 'created_by'", &v),
            ["relation_type"]
        );
        assert_eq!(
            compared_columns("AND t.status NOT IN ('active', 'error')", &v),
            ["status"]
        );
        assert_eq!(
            compared_columns(
                "SET desired_state = 'fatal', sub_type IN ('x', 'active')",
                &v
            ),
            ["desired_state", "sub_type"]
        );
    }

    #[test]
    fn a_bound_value_another_column_or_an_unknown_value_passes() {
        let v = values();
        for sql in [
            "WHERE status = $1 AND status = ANY($2)",
            "WHERE author = 'active'",
            "WHERE status = 'pending'",
            "WHERE status = '{open}' AND status IN {list}",
            "-- status = 'active'\nSELECT 1",
            "WHERE jsonb_typeof(x) = 'error'",
        ] {
            assert!(compared_columns(sql, &v).is_empty(), "{sql}");
        }
    }

    #[test]
    fn violations_are_keyed_by_method_and_column() {
        let item: syn::Item = syn::parse_str(
            "impl Dao { fn find() { sqlx::query(\"SELECT 1 FROM t WHERE status = 'active' AND kind = 'error'\"); sqlx::query(\"UPDATE t SET status = 'error'\"); } }",
        )
        .expect("fixture parses");
        let keys: Vec<String> = judge(
            "sample::dao::impl  for Dao",
            "sample/src/dao.rs",
            sql::scopes(&item),
            &values(),
        )
        .into_iter()
        .map(|v| v.key)
        .collect();
        assert_eq!(
            keys,
            [
                "sample::dao::impl  for Dao::find compares kind to a literal x1",
                "sample::dao::impl  for Dao::find compares status to a literal x2",
            ]
        );
    }
}
