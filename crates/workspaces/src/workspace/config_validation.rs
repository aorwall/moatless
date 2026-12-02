use crate::repository::error::RepositoryError;
use moatless_core::secret_keys::looks_like_secret_key;

/// Whether a git-declared Workspace may not set `key`: Claude Code's
/// `DISABLE_*` and `CLAUDE_CODE_*`, which outrank the CLI's floor, and the
/// pod-wide proxy settings. Not `DO_NOT_TRACK`: the floor sets it for the CLI
/// only, so dropping it would leave a Workspace's Scripts tracked.
pub(crate) fn is_reserved_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("DISABLE_")
        || upper.starts_with("CLAUDE_CODE_")
        || matches!(
            upper.as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "ALL_PROXY"
        )
}

/// Remove each [`is_reserved_env_key`] from `env_vars`, returning the keys
/// removed, sorted.
pub(crate) fn drop_reserved_env_vars(
    env_vars: Option<&mut std::collections::HashMap<String, String>>,
) -> Vec<String> {
    let Some(env_vars) = env_vars else {
        return Vec::new();
    };
    let mut dropped: Vec<String> = env_vars
        .keys()
        .filter(|key| is_reserved_env_key(key))
        .cloned()
        .collect();
    dropped.sort();
    for key in &dropped {
        env_vars.remove(key);
    }
    dropped
}

pub(crate) fn validate_non_secret_env_vars(
    env_vars: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), RepositoryError> {
    let Some(env_vars) = env_vars else {
        return Ok(());
    };
    for key in env_vars.keys() {
        if looks_like_secret_key(key) {
            return Err(RepositoryError::BadRequest(format!(
                "Repository env_vars are non-secret config only; move {key} to scoped secrets"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn the_claude_floor_and_proxy_keys_are_dropped_and_others_kept() {
        let mut env: HashMap<String, String> = [
            "DISABLE_TELEMETRY",
            "CLAUDE_CODE_SUBAGENT_MODEL",
            "do_not_track",
            "https_proxy",
            "NODE_OPTIONS",
            "RUST_LOG",
        ]
        .into_iter()
        .map(|k| (k.to_string(), "x".to_string()))
        .collect();

        let dropped = drop_reserved_env_vars(Some(&mut env));

        assert_eq!(
            dropped,
            [
                "CLAUDE_CODE_SUBAGENT_MODEL",
                "DISABLE_TELEMETRY",
                "https_proxy"
            ]
        );
        let mut kept: Vec<_> = env.keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["NODE_OPTIONS", "RUST_LOG", "do_not_track"]);
        assert!(drop_reserved_env_vars(None).is_empty());
    }
}
