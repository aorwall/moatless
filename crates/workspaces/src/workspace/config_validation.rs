use crate::repository::error::RepositoryError;
use moatless_core::secret_keys::{is_sandbox_floor_key, looks_like_secret_key};

/// Remove each [`is_sandbox_floor_key`] from `env_vars`, returning the keys
/// removed, sorted. Sync calls it for the warning; `is_platform_owned_key` in
/// `sandbox-control` enforces the same rule for rows synced before it.
pub(crate) fn drop_reserved_env_vars(
    env_vars: Option<&mut std::collections::HashMap<String, String>>,
) -> Vec<String> {
    let Some(env_vars) = env_vars else {
        return Vec::new();
    };
    let mut dropped: Vec<String> = env_vars
        .keys()
        .filter(|key| is_sandbox_floor_key(key))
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
    fn the_sandbox_floor_keys_are_dropped_and_others_kept() {
        let mut env: HashMap<String, String> = [
            "DISABLE_TELEMETRY",
            "DISABLE_ESLINT_PLUGIN",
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
        assert_eq!(
            kept,
            [
                "DISABLE_ESLINT_PLUGIN",
                "NODE_OPTIONS",
                "RUST_LOG",
                "do_not_track"
            ]
        );
        assert!(drop_reserved_env_vars(None).is_empty());
    }
}
