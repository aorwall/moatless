//! Default Claude Code `settings.json` for the sandbox.
//!
//! Writes a known-good settings file at `$CLAUDE_CONFIG_DIR/settings.json` so
//! every sandbox boots with the same Claude CLI configuration.
//!
//! Env-var defaults are not written here — see
//! [`moatless_types::agent::CLAUDE_ENV_DEFAULTS`] for why.

use tokio::fs;
use tracing::{info, warn};

/// Absolute `CLAUDE.md` paths to exclude from Claude's memory loading.
///
/// Those instructions are already embedded in the system prompt (see
/// [`crate::agent::options`]), so this stops Claude loading the same file a
/// second time.
pub(super) fn claude_md_excludes(repo_dirs: &[String]) -> Vec<String> {
    repo_dirs
        .iter()
        .map(|dir| format!("{}/CLAUDE.md", dir.trim_end_matches('/')))
        .collect()
}

/// Write the default Claude Code settings file into `claude_config_dir`.
///
/// Always overwrites the file; a failure is logged, since the CLI runs without
/// it. `co_author` swaps the CLI's commit trailer for
/// [`crate::agent::co_author::claude_commit_attribution`].
pub(super) async fn write_claude_code_settings(
    claude_config_dir: &str,
    claude_md_excludes: &[String],
    co_author: Option<&str>,
) {
    let path = format!("{claude_config_dir}/settings.json");
    // `skipWebFetchPreflight`: the preflight asks api.anthropic.com, which no
    // egress zone allows, and WebFetch fails outright when it gets no verdict.
    let mut payload = serde_json::json!({
        "claudeMdExcludes": claude_md_excludes,
        "skipWebFetchPreflight": true,
    });
    if let Some(co_author) = co_author {
        payload["attribution"] = serde_json::json!({
            "commit": crate::agent::co_author::claude_commit_attribution(co_author),
        });
    }

    match fs::write(&path, payload.to_string()).await {
        Ok(()) => info!(path = %path, "Wrote Claude Code settings file"),
        Err(e) => warn!(error = %e, path = %path, "Failed to write Claude Code settings file"),
    }
}

/// Seed `$CLAUDE_CONFIG_DIR/.claude.json`, Claude's user config, before any
/// agent starts: onboarding done, and each of `trusted_dirs` trusted.
///
/// Merges into a file Claude already wrote, so its own state survives. A file
/// that does not parse is left alone rather than replaced.
pub(super) async fn seed_claude_user_config(claude_config_dir: &str, trusted_dirs: &[String]) {
    let path = format!("{claude_config_dir}/.claude.json");
    let existing = match fs::read_to_string(&path).await {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) if value.is_object() => value,
            _ => {
                warn!(path = %path, "Claude user config does not parse; leaving it as it is");
                return;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => {
            warn!(error = %e, path = %path, "Failed to read Claude user config");
            return;
        }
    };
    let seeded = seeded_user_config(existing, trusted_dirs);
    if let Err(e) = fs::create_dir_all(claude_config_dir).await {
        warn!(error = %e, "Failed to create Claude config dir");
        return;
    }
    match fs::write(&path, seeded.to_string()).await {
        Ok(()) => info!(path = %path, trusted = trusted_dirs.len(), "Seeded Claude user config"),
        Err(e) => warn!(error = %e, path = %path, "Failed to write Claude user config"),
    }
}

/// `config` with onboarding marked done and `trusted_dirs` trusted.
///
/// Trust is read per git root, not inherited from a parent: without a
/// `projects[<repo>].hasTrustDialogAccepted` the `Agent` tool refuses
/// `isolation: "worktree"` in that repo, and no person is there to accept
/// the dialog.
fn seeded_user_config(mut config: serde_json::Value, trusted_dirs: &[String]) -> serde_json::Value {
    let Some(root) = config.as_object_mut() else {
        return config;
    };
    root.entry("hasCompletedOnboarding")
        .or_insert(serde_json::Value::Bool(true));
    root.entry("theme")
        .or_insert_with(|| serde_json::Value::String("dark".into()));
    let projects = root
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}));
    if !projects.is_object() {
        *projects = serde_json::json!({});
    }
    if let Some(projects) = projects.as_object_mut() {
        for dir in trusted_dirs {
            let project = projects
                .entry(dir.trim_end_matches('/').to_string())
                .or_insert_with(|| serde_json::json!({}));
            if !project.is_object() {
                *project = serde_json::json!({});
            }
            project["hasTrustDialogAccepted"] = serde_json::Value::Bool(true);
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{
        claude_md_excludes, seed_claude_user_config, seeded_user_config, write_claude_code_settings,
    };

    /// Env defaults belong to `CLAUDE_ENV_DEFAULTS`, where a
    /// scoped value can outrank them. A settings `env` block would win over
    /// that channel, so this file must not carry one.
    #[tokio::test]
    async fn writes_no_env_block() {
        let tmp = TempDir::new().unwrap();
        let claude_config_dir = tmp.path().join(".claude");
        tokio::fs::create_dir_all(&claude_config_dir).await.unwrap();

        write_claude_code_settings(&claude_config_dir.display().to_string(), &[], None).await;

        let contents = tokio::fs::read_to_string(claude_config_dir.join("settings.json"))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&contents).unwrap();

        assert!(parsed.get("env").is_none());
    }

    #[tokio::test]
    async fn overwrites_existing_settings() {
        let tmp = TempDir::new().unwrap();
        let claude_config_dir = tmp.path().join(".claude");
        tokio::fs::create_dir_all(&claude_config_dir).await.unwrap();
        tokio::fs::write(claude_config_dir.join("settings.json"), "stale")
            .await
            .unwrap();

        write_claude_code_settings(&claude_config_dir.display().to_string(), &[], None).await;

        let contents = tokio::fs::read_to_string(claude_config_dir.join("settings.json"))
            .await
            .unwrap();
        assert_ne!(contents, "stale");
        let parsed: serde_json::Value = serde_json::from_str(&contents).unwrap();
        assert!(parsed.get("claudeMdExcludes").is_some());
    }

    #[tokio::test]
    async fn writes_claude_md_excludes_into_settings() {
        let tmp = TempDir::new().unwrap();
        let claude_config_dir = tmp.path().join(".claude");
        tokio::fs::create_dir_all(&claude_config_dir).await.unwrap();
        let excludes = vec![
            "/workspace/api/CLAUDE.md".to_string(),
            "/workspace/web/CLAUDE.md".to_string(),
        ];

        write_claude_code_settings(&claude_config_dir.display().to_string(), &excludes, None).await;

        let contents = tokio::fs::read_to_string(claude_config_dir.join("settings.json"))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&contents).unwrap();
        let listed: Vec<String> = parsed
            .get("claudeMdExcludes")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(listed, excludes);
    }

    async fn written_settings(co_author: Option<&str>) -> serde_json::Value {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().display().to_string();
        write_claude_code_settings(&dir, &[], co_author).await;
        let contents = tokio::fs::read_to_string(tmp.path().join("settings.json"))
            .await
            .unwrap();
        serde_json::from_str(&contents).unwrap()
    }

    #[tokio::test]
    async fn skips_the_web_fetch_preflight() {
        assert_eq!(written_settings(None).await["skipWebFetchPreflight"], true);
    }

    #[tokio::test]
    async fn a_co_author_joins_claude_in_the_commit_trailer() {
        let parsed = written_settings(Some("Ada Lovelace <ada@example.com>")).await;
        assert_eq!(
            parsed["attribution"]["commit"],
            "Co-Authored-By: Claude <noreply@anthropic.com>\n\
             Co-authored-by: Ada Lovelace <ada@example.com>"
        );
        assert!(
            parsed["attribution"].get("pr").is_none(),
            "the PR line stays the CLI's own"
        );
    }

    #[tokio::test]
    async fn without_a_co_author_the_cli_keeps_its_own_trailer() {
        assert!(written_settings(None).await.get("attribution").is_none());
    }

    #[test]
    fn claude_md_excludes_maps_repo_dirs_to_root_claude_md() {
        let dirs = vec!["/workspace/api".to_string(), "/workspace/web/".to_string()];
        assert_eq!(
            claude_md_excludes(&dirs),
            vec![
                "/workspace/api/CLAUDE.md".to_string(),
                "/workspace/web/CLAUDE.md".to_string(),
            ]
        );
    }

    #[test]
    fn claude_md_excludes_empty_when_no_repos() {
        assert!(claude_md_excludes(&[]).is_empty());
    }

    #[test]
    fn a_fresh_user_config_is_onboarded_and_trusts_each_dir() {
        let seeded = seeded_user_config(
            serde_json::json!({}),
            &["/ws".to_string(), "/ws/api/".to_string()],
        );
        assert_eq!(seeded["hasCompletedOnboarding"], true);
        assert_eq!(seeded["theme"], "dark");
        assert_eq!(seeded["projects"]["/ws"]["hasTrustDialogAccepted"], true);
        assert_eq!(
            seeded["projects"]["/ws/api"]["hasTrustDialogAccepted"],
            true
        );
    }

    /// Claude's own state in the file (a chosen theme, a project's history)
    /// survives the seed.
    #[test]
    fn seeding_keeps_what_claude_wrote() {
        let seeded = seeded_user_config(
            serde_json::json!({
                "theme": "light",
                "numStartups": 3,
                "projects": {"/ws/api": {"allowedTools": ["Bash"], "hasTrustDialogAccepted": false}},
            }),
            &["/ws/api".to_string()],
        );
        assert_eq!(seeded["theme"], "light");
        assert_eq!(seeded["numStartups"], 3);
        assert_eq!(seeded["projects"]["/ws/api"]["allowedTools"][0], "Bash");
        assert_eq!(
            seeded["projects"]["/ws/api"]["hasTrustDialogAccepted"],
            true
        );
    }

    #[tokio::test]
    async fn an_unparseable_user_config_is_left_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().display().to_string();
        let path = tmp.path().join(".claude.json");
        std::fs::write(&path, "{not json").unwrap();

        seed_claude_user_config(&dir, &["/ws".to_string()]).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");

        std::fs::remove_file(&path).unwrap();
        seed_claude_user_config(&dir, &["/ws".to_string()]).await;
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["projects"]["/ws"]["hasTrustDialogAccepted"], true);
    }
}
