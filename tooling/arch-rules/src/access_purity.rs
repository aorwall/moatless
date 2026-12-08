//! The access crate decides without a database, a network or a runtime.
//!
//! `decide` is one function every gate trusts, so it stays a pure function of
//! its inputs. Its dependency list is closed: nothing outside [`ALLOWED`], and
//! no `arch-allow` exception, since one reason would admit a database client.
//! `serde` and `serde_json` parse a policy body; neither does I/O.

use anyhow::Result;

use crate::Violation;
use crate::workspace::Workspace;

pub const RULE: &str = "access-purity";

const PACKAGE: &str = "moatless-access";

/// What the access crate may depend on, build dependencies included.
pub const ALLOWED: &[&str] = &["serde", "serde_json"];

pub fn check(ws: &Workspace) -> Result<Vec<Violation>> {
    let Some(member) = ws.member(PACKAGE) else {
        return Ok(vec![Violation::at(
            RULE,
            PACKAGE,
            "the access crate is not a workspace member, so nothing keeps it pure",
            "Cargo.toml",
        )]);
    };
    Ok(member
        .dependencies
        .iter()
        .filter(|d| d.kind.as_deref() != Some("dev") && !ALLOWED.contains(&d.name.as_str()))
        .map(|d| {
            Violation::at(
                RULE,
                format!("{PACKAGE} -> {}", d.name),
                "the access crate's dependency list is closed: decide stays pure",
                ws.relative(&member.dir.join("Cargo.toml")),
            )
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    #[test]
    fn any_dependency_outside_the_list_is_refused() {
        let mut f = Fixture::new();
        f.member("helper", "", "");
        f.member("moatless-access", "helper = { path = '../helper' }", "");
        let found = check(&f.load()).expect("check");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].key, "moatless-access -> helper");
    }

    #[test]
    fn a_missing_crate_is_reported_rather_than_passed() {
        let mut f = Fixture::new();
        f.member("other", "", "");
        assert_eq!(check(&f.load()).expect("check").len(), 1);
    }
}
