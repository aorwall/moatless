//! Write-time refusals: credentials that only the backend's GitHub proxy and
//! model gateway may present, and the network secrets route secrets replaced.

use moatless_core::secret_keys::{is_process_control_key, is_proxied_credential_key};
use moatless_types::secret::SecretKind;

use super::error::SecretError;
use super::models::SecretRecord;

/// Value prefixes of the GitHub tokens that the GitHub proxy presents.
const GITHUB_TOKEN_PREFIXES: &[&str] = &["ghp_", "github_pat_", "gho_", "ghu_", "ghs_"];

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

/// Refuses a value under a key that no sandbox is given: a person who saved
/// one would be told it was stored and never see it arrive.
pub(super) fn refuse_undelivered_key(key: &str) -> Result<(), SecretError> {
    if is_process_control_key(key) {
        return Err(SecretError::BadRequest(format!(
            "{key} controls how a process starts, so it never reaches a sandbox as a secret; \
             set it in the workspace's envVars or in the command that needs it"
        )));
    }
    Ok(())
}

/// Refuses a value holding a NUL byte, which no environment variable can
/// carry: a sandbox given one could not start a process.
pub(super) fn refuse_nul_value(key: &str, value: Option<&str>) -> Result<(), SecretError> {
    if value.is_some_and(|value| value.contains('\0')) {
        return Err(SecretError::BadRequest(format!(
            "the value of {key} holds a NUL byte, which an environment variable cannot carry"
        )));
    }
    Ok(())
}

/// Where a credential for one host now lives, for each refusal of a binding.
const BINDING_MOVED: &str = "a team credential for a host is a route secret, which a \
     person adds to the deployment's Helm values; a one-off credential is a task secret, \
     which the agent asks for with `moat secret request` and uses with `moat secret run`";

/// Refuses a request that binds a secret to hosts, methods or paths: no
/// secret is bound now, and dropping the binding would store a plain secret
/// the writer meant to keep out of the pod.
pub(super) fn refuse_binding(binds: bool) -> Result<(), SecretError> {
    if binds {
        return Err(SecretError::BadRequest(format!(
            "a secret can no longer be bound to hosts, methods or paths: {BINDING_MOVED}"
        )));
    }
    Ok(())
}

/// Refuses changing a network secret stored before route secrets. Deleting
/// it is the one write left: it reaches no sandbox, and a new value or a
/// cleared binding would make it a plain secret every pod gets.
pub(super) fn refuse_network_secret_write(
    existing: Option<&SecretRecord>,
) -> Result<(), SecretError> {
    match existing {
        Some(record) if record.is_network() => Err(SecretError::BadRequest(format!(
            "{} is a network secret, which is no longer used; delete it, then save it again \
             if it should reach the sandbox as a plain secret. Otherwise {BINDING_MOVED}",
            record.key
        ))),
        _ => Ok(()),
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
}
