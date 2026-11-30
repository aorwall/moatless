//! The auth tokens a pod is handed, and the mint that issues them.

use super::*;

/// Auth tokens delivered to a sandbox pod.
#[derive(Clone, Copy)]
pub struct SandboxAuthTokens<'a> {
    /// Sits on the pod spec (`SANDBOX_BOOTSTRAP_TOKEN`) and authenticates only
    /// the sandbox's initial `GetCredentials` call; the long-lived user token
    /// instead travels over that credential channel (see `secrets.rs`).
    pub bootstrap: &'a str,
}

impl<'a> SandboxAuthTokens<'a> {
    /// Borrow the owned [`MintedSandboxTokens`] into the pod-spec view.
    pub fn from_minted(minted: &'a MintedSandboxTokens) -> Self {
        Self {
            bootstrap: minted.bootstrap.as_str(),
        }
    }
}

/// Mint the auth tokens a sandbox pod needs from config.
///
/// Callers borrow the result into [`SandboxAuthTokens`] via
/// [`SandboxAuthTokens::from_minted`].
pub fn mint_sandbox_tokens(
    config: &Config,
    task_id: &str,
    user_id: &str,
    generation: i64,
) -> Result<MintedSandboxTokens, SandboxError> {
    let secret = config
        .sandbox
        .task_token_secret
        .as_deref()
        .ok_or_else(|| SandboxError::ConfigMissing("TASK_TOKEN_SECRET".to_string()))?;
    jwt::mint_sandbox_tokens(
        user_id,
        user_id,
        task_id,
        generation,
        secret,
        config.sandbox.bootstrap_token_ttl_secs,
    )
    .map_err(|source| SandboxError::JwtSigning {
        purpose: "the sandbox task token",
        source,
    })
}
