//! Commit statuses as T3's checks, ported from T3 Code's
//! `forgejoPullRequestJson.ts` and `forgejoRequiredChecks.ts`.

use moatless_types::pull_request_conversation::{PullRequestCheck, PullRequestCheckStatus};
use serde::Deserialize;

/// One commit status.
#[derive(Debug, Deserialize)]
pub(crate) struct WireStatus {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    context: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    target_url: Option<String>,
    #[serde(default)]
    updated_at: String,
}

/// What the branch endpoint reports of the governing protection rule.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct WireBranchProtection {
    #[serde(default)]
    enable_status_check: bool,
    #[serde(default)]
    status_check_contexts: Option<Vec<String>>,
}

/// Forgejo Actions reports a job that did not run as `skipped`, a cancelled
/// one as `failure`, and `warning` as finished without passing; only
/// `pending` and unknown states hold a watch open.
fn status(state: &str) -> PullRequestCheckStatus {
    match state {
        "success" => PullRequestCheckStatus::Success,
        "failure" | "error" => PullRequestCheckStatus::Failure,
        "skipped" => PullRequestCheckStatus::Skipped,
        "warning" => PullRequestCheckStatus::Neutral,
        _ => PullRequestCheckStatus::Pending,
    }
}

/// The newest status per context, its URL resolved against `pull_url`.
pub(crate) fn checks(statuses: &[WireStatus], pull_url: &str) -> Vec<PullRequestCheck> {
    let base = reqwest::Url::parse(pull_url).ok();
    let mut newest: Vec<&WireStatus> = Vec::new();
    for row in statuses {
        let name = if row.context.is_empty() {
            "check"
        } else {
            &row.context
        };
        let key = |status: &WireStatus| {
            if status.context.is_empty() {
                "check".to_string()
            } else {
                status.context.clone()
            }
        };
        match newest.iter_mut().find(|known| key(known) == name) {
            Some(known) => {
                if (row.updated_at.as_str(), row.id) > (known.updated_at.as_str(), known.id) {
                    *known = row;
                }
            }
            None => newest.push(row),
        }
    }
    newest
        .into_iter()
        .map(|row| PullRequestCheck {
            name: if row.context.is_empty() {
                "check".to_string()
            } else {
                row.context.clone()
            },
            status: status(&row.status),
            description: row.description.clone().filter(|d| !d.is_empty()),
            url: row
                .target_url
                .as_deref()
                .filter(|url| !url.is_empty())
                .and_then(|url| match &base {
                    Some(base) => base.join(url).ok(),
                    None => reqwest::Url::parse(url).ok(),
                })
                .map(String::from),
            required: None,
        })
        .collect()
}

/// `checks` with the base branch's required contexts marked, and a pending
/// row for each required context no status matched, as Forgejo holds one.
/// A pattern this matcher cannot evaluate adds a pending row rather than
/// letting the policy pass unchecked.
pub(crate) fn mark_required(
    mut checks: Vec<PullRequestCheck>,
    branch: &WireBranchProtection,
) -> Vec<PullRequestCheck> {
    let contexts: Vec<&String> = if branch.enable_status_check {
        branch.status_check_contexts.iter().flatten().collect()
    } else {
        Vec::new()
    };
    let mut patterns: Vec<&str> = Vec::new();
    for context in contexts {
        if !patterns.contains(&context.as_str()) {
            patterns.push(context);
        }
    }
    if patterns.is_empty() {
        return checks;
    }
    let unsupported: Vec<&str> = patterns
        .iter()
        .copied()
        .filter(|pattern| pattern.contains(['[', ']', '{', '}', '\\']))
        .collect();
    if !unsupported.is_empty() {
        checks.extend(unsupported.into_iter().map(|name| PullRequestCheck {
            name: name.to_string(),
            status: PullRequestCheckStatus::Pending,
            description: Some("Required check pattern cannot be evaluated.".to_string()),
            url: None,
            required: None,
        }));
        return checks;
    }
    let missing: Vec<PullRequestCheck> = patterns
        .iter()
        .filter(|pattern| {
            !pattern.trim().is_empty() && !checks.iter().any(|check| matches(pattern, &check.name))
        })
        .map(|pattern| PullRequestCheck {
            name: (*pattern).to_string(),
            status: PullRequestCheckStatus::Pending,
            description: None,
            url: None,
            required: Some(true),
        })
        .collect();
    for check in &mut checks {
        if patterns.iter().any(|pattern| matches(pattern, &check.name)) {
            check.required = Some(true);
        }
    }
    checks.extend(missing);
    checks
}

/// Forgejo's `gobwas/glob` with no separator: `*` matches any run, `/`
/// included, and `?` one character. Linear two-pointer, rather than a regex
/// that backtracks polynomially per `*`.
fn matches(glob: &str, name: &str) -> bool {
    let pattern: Vec<char> = glob.chars().collect();
    let text: Vec<char> = name.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut resume = 0;
    while t < text.len() {
        // The wildcard first, so a literal `*` in the name never consumes it.
        if pattern.get(p) == Some(&'*') {
            star = Some(p);
            p += 1;
            resume = t;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if let Some(s) = star {
            p = s + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    while pattern.get(p) == Some(&'*') {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_row(context: &str, state: &str, at: &str) -> WireStatus {
        WireStatus {
            id: None,
            context: context.into(),
            status: state.into(),
            description: None,
            target_url: Some("/o/r/actions/runs/1".into()),
            updated_at: at.into(),
        }
    }

    #[test]
    fn the_newest_status_per_context_wins_with_its_url_resolved() {
        let rows = [
            status_row("ci / test", "pending", "2026-01-01T00:00:00Z"),
            status_row("ci / test", "success", "2026-01-01T00:01:00Z"),
        ];
        let checks = checks(&rows, "https://git.example/o/r/pulls/5");
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, PullRequestCheckStatus::Success);
        assert_eq!(
            checks[0].url.as_deref(),
            Some("https://git.example/o/r/actions/runs/1")
        );
    }

    #[test]
    fn required_contexts_are_marked_and_missing_ones_held_pending() {
        let rows = [status_row("ci / test", "success", "t")];
        let protection = WireBranchProtection {
            enable_status_check: true,
            status_check_contexts: Some(vec!["ci / *".into(), "deploy".into()]),
        };
        let marked = mark_required(checks(&rows, "https://h/p"), &protection);
        assert_eq!(marked[0].required, Some(true));
        assert_eq!(marked[1].name, "deploy");
        assert_eq!(marked[1].status, PullRequestCheckStatus::Pending);
    }

    #[test]
    fn globs_match_as_forgejo_matches_them() {
        assert!(matches("ci/*", "ci/a/b"));
        assert!(matches("c?", "ci"));
        assert!(!matches("ci", "cid"));
        assert!(matches("a*b*c", "aXbYbZc"));
    }
}
