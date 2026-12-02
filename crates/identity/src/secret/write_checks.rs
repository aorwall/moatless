//! Write-time refusals for credentials that only the backend's GitHub proxy
//! and model gateway may present.

use moatless_core::secret_keys::is_proxied_credential_key;
use moatless_types::secret::SecretKind;

use super::error::SecretError;

/// Value prefixes of the GitHub tokens that the GitHub proxy presents.
const GITHUB_TOKEN_PREFIXES: &[&str] = &["ghp_", "github_pat_", "gho_", "ghu_", "ghs_"];

/// Hosts whose credentials only the GitHub proxy and the model gateway add.
const PROXIED_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "uploads.github.com",
    "api.anthropic.com",
    "api.openai.com",
];

/// Refuses a GitHub token or an Anthropic key stored under a key that
/// [`is_proxied_credential_key`] does not name: the pod would get it and call
/// GitHub or Anthropic past the proxy and its policy. Catches a mistake, not
/// an encoded value.
pub(super) fn refuse_proxied_credential_value(
    kind: SecretKind,
    key: &str,
    value: Option<&str>,
) -> Result<(), SecretError> {
    let Some(value) = value.map(str::trim_start) else {
        return Ok(());
    };
    if kind == SecretKind::Internal || is_proxied_credential_key(key) {
        return Ok(());
    }
    if GITHUB_TOKEN_PREFIXES.iter().any(|p| value.starts_with(p)) {
        return Err(SecretError::BadRequest(format!(
            "{key} holds a GitHub token, which would reach the sandbox past the GitHub \
             proxy; connect GitHub in Moatless instead"
        )));
    }
    if value.starts_with("sk-ant-") {
        return Err(SecretError::BadRequest(format!(
            "{key} holds an Anthropic key, which would reach the sandbox; store it as \
             ANTHROPIC_API_KEY, which only the model gateway reads"
        )));
    }
    Ok(())
}

/// Refuses moving a secret's kind out of `Internal` without a new value: the
/// stored value skipped [`refuse_proxied_credential_value`] as `Internal`, and
/// would reach the pod under its new kind unchecked.
pub(super) fn refuse_kind_change_out_of_internal(
    existing: SecretKind,
    kind: SecretKind,
    value: Option<&str>,
) -> Result<(), SecretError> {
    if existing == SecretKind::Internal && kind != existing && value.is_none() {
        return Err(SecretError::BadRequest(
            "an internal secret changes kind only with a new value".to_string(),
        ));
    }
    Ok(())
}

/// Refuses binding a network secret to a host in [`PROXIED_HOSTS`], where it
/// would carry a credential past the proxy that owns that host.
pub(super) fn refuse_proxied_hosts(hosts: Option<&[String]>) -> Result<(), SecretError> {
    let name = |host: &str| {
        host.split_once(':')
            .map_or(host, |(name, _)| name)
            .to_string()
    };
    match hosts
        .unwrap_or_default()
        .iter()
        .map(|host| name(host))
        .find(|host| PROXIED_HOSTS.contains(&host.as_str()))
    {
        Some(host) => Err(SecretError::BadRequest(format!(
            "a secret cannot be bound to {host}: the GitHub proxy and the model gateway \
             add the credentials for it"
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(kind: SecretKind, key: &str, value: &str) -> bool {
        refuse_proxied_credential_value(kind, key, Some(value)).is_err()
    }

    #[test]
    fn a_github_token_or_anthropic_key_under_another_key_is_refused() {
        for (key, value) in [
            ("MY_GH_PAT", "ghp_abc"),
            ("GH_PAT", " github_pat_abc"),
            ("APP_TOKEN", "gho_abc"),
            ("USER_TOKEN", "ghu_abc"),
            ("BOT_TOKEN", "ghs_abc"),
            ("CLAUDE_KEY", "sk-ant-api03-abc"),
        ] {
            assert!(refused(SecretKind::Env, key, value), "{key}");
            assert!(refused(SecretKind::RuntimeFile, key, value), "{key}");
        }
    }

    #[test]
    fn the_keys_the_backend_strips_still_take_their_credentials() {
        assert!(!refused(
            SecretKind::ProviderToken,
            "GITHUB_TOKEN",
            "gho_abc"
        ));
        assert!(!refused(SecretKind::Env, "GH_TOKEN", "ghp_abc"));
        assert!(!refused(
            SecretKind::Env,
            "ANTHROPIC_API_KEY",
            "sk-ant-api03-abc"
        ));
        assert!(!refused(SecretKind::Internal, "OAUTH_STASH", "ghu_abc"));
        assert!(!refused(SecretKind::Env, "LINEAR_API_KEY", "lin_api_abc"));
        assert!(refuse_proxied_credential_value(SecretKind::Env, "X", None).is_ok());
    }

    #[test]
    fn a_secret_cannot_be_bound_to_a_github_or_model_host() {
        for host in [
            "api.github.com",
            "github.com:443",
            "api.anthropic.com",
            "api.openai.com",
        ] {
            let hosts = [host.to_string()];
            assert!(refuse_proxied_hosts(Some(&hosts)).is_err(), "{host}");
        }
        let fine = ["api.linear.app".to_string(), "git.example.com".to_string()];
        assert!(refuse_proxied_hosts(Some(&fine)).is_ok());
        assert!(refuse_proxied_hosts(None).is_ok());
    }
}
