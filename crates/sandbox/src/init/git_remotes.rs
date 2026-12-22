//! Keep the git URLs whose origin the credential broker answers plain and
//! pointed at this pod's backend origin.
//!
//! A credential in a URL outranks every credential helper, so a token written
//! into `remote.<name>.url` or a `url.<base>.insteadOf` base keeps being sent
//! after it expires. A URL on the backend's host at another port (`:8080`
//! before the sandbox listener) matches no helper and no port the sandbox
//! `NetworkPolicy` admits. `.git/config` is in the workspace snapshot, so a
//! restored sandbox brings such URLs back; [`scrub_workspace`] runs on every
//! start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

use tokio::process::Command;
use tracing::{info, warn};

use crate::git_command;

/// How deep under the workspace to look for checkouts: deep enough for an
/// isolated Member checkout at `.moatless/members/<task>/<repo>`.
const MAX_DEPTH: usize = 4;

/// Directories never holding a checkout worth the walk.
const SKIPPED_DIRS: [&str; 2] = ["node_modules", "target"];

/// The `scheme://host[:port]` origin of an `http(s)` URL. `None` for any
/// other URL.
pub(crate) fn url_origin(url: &str) -> Option<String> {
    split_http_url(url).map(|parts| parts.origin)
}

/// The origins whose git URLs [`scrub_workspace`] rewrites.
pub(crate) struct BrokerOrigins<'a> {
    /// Every origin the broker answers, `backend` among them.
    pub(crate) answered: &'a [String],
    /// This pod's backend origin, from `BACKEND_API_URL`.
    pub(crate) backend: Option<&'a str>,
}

impl BrokerOrigins<'_> {
    /// `url` rewritten, or `None` when it needs nothing: moved onto
    /// [`Self::backend`] when it names a `/git/` path on the backend's host at
    /// another origin, and without its userinfo when its origin is answered.
    /// Any other URL keeps its credential: no helper answers its host, so
    /// stripping it would leave git with nothing.
    pub(crate) fn rewrite(&self, url: &str) -> Option<String> {
        let parts = split_http_url(url)?;
        // Only `/git/` is the backend's: a local sandbox's backend is
        // `127.0.0.1`, which other loopback remotes share.
        let moved_to = self.backend.filter(|backend| {
            parts.path.starts_with("/git/")
                && !backend.eq_ignore_ascii_case(&parts.origin)
                && origin_host(backend).eq_ignore_ascii_case(origin_host(&parts.origin))
        });
        // A moved URL drops its userinfo too: the broker answers the backend.
        if let Some(backend) = moved_to {
            return Some(format!("{backend}{}", parts.path));
        }
        let answered = self
            .answered
            .iter()
            .any(|answered| answered.eq_ignore_ascii_case(&parts.origin));
        (parts.has_userinfo && answered).then_some(parts.plain)
    }
}

/// The host of a `scheme://host[:port]` origin, port dropped.
fn origin_host(origin: &str) -> &str {
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

struct HttpUrlParts {
    origin: String,
    plain: String,
    path: String,
    has_userinfo: bool,
}

fn split_http_url(url: &str) -> Option<HttpUrlParts> {
    let scheme_len = ["https://", "http://"]
        .into_iter()
        .find(|scheme| {
            url.get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        })?
        .len();
    let (scheme, rest) = url.split_at(scheme_len);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let (has_userinfo, host) = match authority.rsplit_once('@') {
        Some((_, host)) => (true, host),
        None => (false, authority),
    };
    if host.is_empty() {
        return None;
    }
    Some(HttpUrlParts {
        origin: format!("{}{host}", scheme.to_ascii_lowercase()),
        plain: format!("{scheme}{host}{path}"),
        path: path.to_string(),
        has_userinfo,
    })
}

/// Apply [`BrokerOrigins::rewrite`] to the global git config and to every
/// checkout under `workspace_dir`. Best-effort: a failure is logged and the
/// start goes on.
pub(crate) async fn scrub_workspace(workspace_dir: &Path, origins: &BrokerOrigins<'_>) {
    if origins.answered.is_empty() {
        return;
    }
    let root = workspace_dir.to_path_buf();
    let checkouts = tokio::task::spawn_blocking(move || find_checkouts(&root))
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, "Finding checkouts to scrub panicked");
            Vec::new()
        });

    let mut scrubbed = scrub_config(&ConfigScope::Global, origins).await;
    for checkout in checkouts {
        scrubbed += scrub_config(&ConfigScope::Local(checkout), origins).await;
    }
    if scrubbed > 0 {
        info!(
            entries = scrubbed,
            "Rewrote git remote URLs to the broker's plain origins"
        );
    }
}

/// Every directory holding a `.git` within [`MAX_DEPTH`] of `root`, not
/// descending into a checkout or through a symlink.
fn find_checkouts(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        if dir.join(".git").exists() {
            found.push(dir);
            continue;
        }
        if depth == MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
            let skipped = SKIPPED_DIRS.iter().any(|name| entry.file_name() == *name);
            if is_dir && !skipped {
                pending.push((entry.path(), depth + 1));
            }
        }
    }
    found
}

enum ConfigScope {
    Global,
    Local(PathBuf),
}

/// One scope's entries rewritten by [`BrokerOrigins::rewrite`]; returns how
/// many.
async fn scrub_config(scope: &ConfigScope, origins: &BrokerOrigins<'_>) -> usize {
    let entries = list_entries(scope).await;
    let mut scrubbed = 0;

    // A remote keeps its keys; only the values change.
    let mut remote_values: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    // A rewrite's base is its section name, so the section itself has to go.
    let mut url_sections: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (key, value) in &entries {
        if key.starts_with("remote.") {
            remote_values.entry(key).or_default().push(value);
        } else if let Some((base, variable)) = key
            .strip_prefix("url.")
            .and_then(|rest| rest.rsplit_once('.'))
        {
            url_sections
                .entry(base)
                .or_default()
                .push((variable, value));
        }
    }

    for (key, values) in remote_values {
        if !values.iter().any(|value| origins.rewrite(value).is_some()) {
            continue;
        }
        let mut ok = run_git(scope, &["--unset-all", key]).await;
        for value in &values {
            let plain = origins.rewrite(value);
            scrubbed += usize::from(plain.is_some());
            ok &= run_git(scope, &["--add", key, plain.as_deref().unwrap_or(value)]).await;
        }
        report(ok, scope, key);
    }

    for (base, rewrites) in &url_sections {
        let Some(plain) = origins.rewrite(base) else {
            continue;
        };
        let mut ok = run_git(scope, &["--remove-section", &format!("url.{base}")]).await;
        let existing = url_sections.get(plain.as_str());
        for (variable, value) in rewrites {
            // A rewrite onto its own plain base does nothing, and one the
            // plain base already holds would be a duplicate.
            if *value != plain && !existing.is_some_and(|held| held.contains(&(*variable, *value)))
            {
                ok &= run_git(scope, &["--add", &format!("url.{plain}.{variable}"), value]).await;
            }
        }
        // The section name holds the credential, so it stays out of the log.
        report(ok, scope, "url.<base>.insteadOf");
        scrubbed += rewrites.len();
    }
    scrubbed
}

fn report(ok: bool, scope: &ConfigScope, key: &str) {
    if !ok {
        let dir = match scope {
            ConfigScope::Global => "global".to_string(),
            ConfigScope::Local(dir) => dir.display().to_string(),
        };
        warn!(scope = %dir, key, "Failed to remove a credential from a git URL");
    }
}

/// Every remote URL and URL rewrite in `scope`, as `(key, value)`.
async fn list_entries(scope: &ConfigScope) -> Vec<(String, String)> {
    let output = git_config(
        scope,
        &[
            "-z",
            "--get-regexp",
            r"^(remote\..*\.(url|pushurl)|url\..*\.(insteadof|pushinsteadof))$",
        ],
    )
    .await;
    // Exit 1 is "no entry matched".
    let Some(output) = output.ok().filter(|output| output.status.success()) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter_map(|entry| {
            let (key, value) = entry.split_once('\n')?;
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

/// Run `git config <args>` in `scope`. Logs nothing itself: git's stderr can
/// echo a key that holds a credential.
async fn run_git(scope: &ConfigScope, args: &[&str]) -> bool {
    git_config(scope, args)
        .await
        .is_ok_and(|output| output.status.success())
}

async fn git_config(scope: &ConfigScope, args: &[&str]) -> std::io::Result<Output> {
    let (mut command, level) = match scope {
        ConfigScope::Global => (Command::from(git_command::plain()), "--global"),
        ConfigScope::Local(dir) => (git_command::for_checkout(dir).await?, "--local"),
    };
    command.args(["config", level]).args(args).output().await
}

#[cfg(test)]
mod tests {
    use super::*;

    const GITHUB: &str = "https://github.com";

    const BACKEND: &str = "http://backend:8081";

    fn answered() -> Vec<String> {
        vec![GITHUB.to_string(), BACKEND.to_string()]
    }

    fn rewrite(url: &str) -> Option<String> {
        BrokerOrigins {
            answered: &answered(),
            backend: Some(BACKEND),
        }
        .rewrite(url)
    }

    #[test]
    fn only_a_broker_origin_loses_its_userinfo() {
        assert_eq!(
            rewrite("https://x-access-token:ghs_old@github.com/o/r"),
            Some("https://github.com/o/r".to_string())
        );
        assert_eq!(
            rewrite("http://x:jwt@backend:8081/git/r.git"),
            Some("http://backend:8081/git/r.git".to_string())
        );
        // Already plain.
        assert_eq!(rewrite("https://github.com/o/r"), None);
        assert_eq!(rewrite("http://backend:8081/git/r.git"), None);
        // No helper answers GitLab, so its token is all git has.
        assert_eq!(rewrite("https://oauth2:glpat@gitlab.com/o/r"), None);
        assert_eq!(rewrite("git@github.com:o/r.git"), None);
    }

    /// A checkout cloned before the sandbox listener names the backend's main
    /// port, which neither the helper nor the `NetworkPolicy` admits.
    #[test]
    fn the_backend_host_at_another_port_moves_to_the_pods_origin() {
        assert_eq!(
            rewrite("http://backend:8080/git/r.git"),
            Some("http://backend:8081/git/r.git".to_string())
        );
        assert_eq!(
            rewrite("http://x:jwt@BACKEND:8080/git/r.git"),
            Some("http://backend:8081/git/r.git".to_string())
        );
        assert_eq!(
            rewrite("http://backend/git/r.git"),
            Some("http://backend:8081/git/r.git".to_string())
        );
        // Another host, even one sharing the port, is not the backend.
        assert_eq!(rewrite("http://backend-2:8080/git/r.git"), None);
        // Nor is a path the git proxy does not serve on the backend's host.
        assert_eq!(rewrite("http://backend:3000/o/r"), None);
        assert_eq!(
            BrokerOrigins {
                answered: &answered(),
                backend: None,
            }
            .rewrite("http://backend:8080/git/r.git"),
            None
        );
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// The restored-snapshot shape: a checkout whose `.git/config` carries an
    /// expired token in `origin` and in a URL rewrite.
    #[tokio::test]
    async fn a_restored_config_with_an_embedded_token_is_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("api");
        let member = tmp.path().join(".moatless/members/t1/api");
        let gitlab = tmp.path().join("infra");
        for dir in [&primary, &member, &gitlab] {
            std::fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "--quiet"]);
        }
        git(
            &primary,
            &[
                "remote",
                "add",
                "origin",
                "https://x-access-token:ghs_old@github.com/o/api.git",
            ],
        );
        git(
            &primary,
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                "https://ghs_old@github.com/o/api.git",
            ],
        );
        git(
            &primary,
            &[
                "config",
                "--add",
                "url.https://x-access-token:ghs_old@github.com/.insteadOf",
                "https://github.com/",
            ],
        );
        git(
            &primary,
            &[
                "config",
                "--add",
                "url.https://x-access-token:ghs_old@github.com/.insteadOf",
                "git@github.com:",
            ],
        );
        git(
            &member,
            &[
                "remote",
                "add",
                "origin",
                "https://x-access-token:ghs_old@github.com/o/api.git",
            ],
        );
        git(
            &gitlab,
            &[
                "remote",
                "add",
                "origin",
                "https://oauth2:glpat@gitlab.com/o/infra.git",
            ],
        );

        // The global scope is the developer's own here, so only the local ones
        // run.
        let found = find_checkouts(tmp.path());
        assert_eq!(found.len(), 3);
        let answered = answered();
        let origins = BrokerOrigins {
            answered: &answered,
            backend: Some(BACKEND),
        };
        for dir in found {
            scrub_config(&ConfigScope::Local(dir), &origins).await;
        }

        let config = std::fs::read_to_string(primary.join(".git/config")).unwrap();
        assert!(!config.contains("ghs_old"), "{config}");
        assert_eq!(
            git(&primary, &["config", "remote.origin.url"]),
            "https://github.com/o/api.git"
        );
        assert_eq!(
            git(&primary, &["config", "remote.origin.pushurl"]),
            "https://github.com/o/api.git"
        );
        // The rewrite onto itself is dropped; the SSH one survives, plain.
        assert_eq!(
            git(
                &primary,
                &[
                    "config",
                    "--local",
                    "--get-all",
                    "url.https://github.com/.insteadOf"
                ]
            ),
            "git@github.com:"
        );
        assert_eq!(
            git(&member, &["config", "remote.origin.url"]),
            "https://github.com/o/api.git"
        );
        assert_eq!(
            git(&gitlab, &["config", "remote.origin.url"]),
            "https://oauth2:glpat@gitlab.com/o/infra.git"
        );
    }

    /// The OP-1184 shape: a snapshot taken while the backend's git proxy was on
    /// port 8080 restored into a pod whose `BACKEND_API_URL` names 8081.
    #[tokio::test]
    async fn a_restored_checkout_on_the_old_backend_port_is_moved() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("ops");
        std::fs::create_dir_all(&checkout).unwrap();
        git(&checkout, &["init", "--quiet"]);
        git(
            &checkout,
            &["remote", "add", "origin", "http://backend:8080/git/r1"],
        );
        git(
            &checkout,
            &["remote", "add", "github", "https://github.com/o/ops.git"],
        );
        for base in [
            "http://backend:8080/git/gitlab/",
            "http://backend:8081/git/gitlab/",
        ] {
            git(
                &checkout,
                &[
                    "config",
                    "--add",
                    &format!("url.{base}.insteadOf"),
                    "https://gitlab.com/",
                ],
            );
        }

        let answered = answered();
        let origins = BrokerOrigins {
            answered: &answered,
            backend: Some(BACKEND),
        };
        scrub_config(&ConfigScope::Local(checkout.clone()), &origins).await;

        assert_eq!(
            git(&checkout, &["config", "remote.origin.url"]),
            "http://backend:8081/git/r1"
        );
        assert_eq!(
            git(&checkout, &["config", "remote.github.url"]),
            "https://github.com/o/ops.git"
        );
        let config = std::fs::read_to_string(checkout.join(".git/config")).unwrap();
        assert!(!config.contains(":8080"), "{config}");
        assert_eq!(
            git(
                &checkout,
                &[
                    "config",
                    "--local",
                    "--get-all",
                    "url.http://backend:8081/git/gitlab/.insteadOf"
                ]
            ),
            "https://gitlab.com/"
        );
    }

    #[test]
    fn the_walk_stops_at_a_checkout_and_skips_build_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["api/.git", "api/vendor/lib/.git", "web/node_modules/x/.git"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        assert_eq!(find_checkouts(tmp.path()), vec![tmp.path().join("api")]);
    }
}
