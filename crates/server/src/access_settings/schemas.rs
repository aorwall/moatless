//! Access-settings wire contracts.

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitHubProviderTokenStatusResponse {
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// How the stored credential mints a token: `github_app` for a GitHub App
    /// user token, `github_app_installation` for an installation, `secret_ref`
    /// for a Personal Access Token held in the secret store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    /// Whether a Personal Access Token is standing in front of a GitHub App
    /// credential that `DELETE /settings/github/pat` can put back. A PAT with
    /// nothing behind it is the only credential there is, not an override.
    pub has_pat_override: bool,
    /// Whether `GET /auth/github-app/connect` can run on this deployment. False
    /// leaves a Personal Access Token as the only way to connect.
    pub app_connect_available: bool,
    /// Whether `PUT /settings/github/pat` accepts a token on this deployment.
    pub pat_connect_available: bool,
}

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SaveGitHubProviderTokenRequest {
    pub token: String,
}

impl std::fmt::Debug for SaveGitHubProviderTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveGitHubProviderTokenRequest")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitHubInstallationOption {
    pub installation_id: u64,
    pub account_login: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    /// Permission name to level (`read`/`write`) for this installation, as
    /// GitHub reports it. A permission the App was never granted is absent
    /// rather than `"none"`, so an operator reading this list sees a gap as a
    /// missing row.
    #[serde(default)]
    pub permissions: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitHubAppOption {
    pub github_app_key: String,
    pub name: String,
    pub install_url: String,
    pub installations: Vec<GitHubInstallationOption>,
    /// The Bot user staffing this App, when one has been created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_user_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitHubAppsResponse {
    pub apps: Vec<GitHubAppOption>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexAgentHarnessCredentialStatusResponse {
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// "`device_code`" | "`auth_json`" | "`api_key`" — which save path produced
    /// the row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    /// Email reported by ChatGPT account on the `id_token` (device-code flow
    /// only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// ChatGPT plan type (e.g., "plus", "pro").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    /// True when the stored credential hit a permanent refresh failure and the
    /// user must sign in again. Absent when no credential exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_reconnect: Option<bool>,
}

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SaveCodexAgentHarnessCredentialRequest {
    pub auth_json: String,
}

impl std::fmt::Debug for SaveCodexAgentHarnessCredentialRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveCodexAgentHarnessCredentialRequest")
            .field("auth_json", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexDeviceCodeStartResponse {
    pub device_auth_id: String,
    pub user_code: String,
    pub verification_url: String,
    pub interval_secs: u64,
    pub expires_in_secs: u64,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodexDeviceCodePollRequest {
    pub device_auth_id: String,
    pub user_code: String,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum CodexDeviceCodePollResponse {
    Pending,
    Success {
        connected: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        plan_type: Option<String>,
    },
    Expired,
}

/// One person's connection to one Forgejo instance.
///
/// There is no `login`, unlike every sibling here: a `read:repository` token
/// can't reach Forgejo's `user` endpoint, so validating one only learns that it
/// works.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ForgejoProviderTokenStatusResponse {
    pub host: String,
    pub connected: bool,
    /// How the stored credential resolves: `secret_ref` for a personal access
    /// token held in the secret store, `forgejo_oauth` for an OAuth2
    /// credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    /// Whether a personal access token is standing in front of an OAuth
    /// credential that `DELETE /settings/forgejo/{host}/pat` can put back.
    pub has_pat_override: bool,
    /// Whether this instance has a registered OAuth2 application. False leaves
    /// a personal access token as the only way to connect.
    pub oauth_available: bool,
}

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SaveForgejoProviderTokenRequest {
    /// The instance, as a host or a URL. Only its host is kept.
    pub base_url: String,
    /// A Forgejo personal access token must name its scopes, and this one needs
    /// `read:repository` to clone and `write:repository` to push.
    pub token: String,
}

impl std::fmt::Debug for SaveForgejoProviderTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveForgejoProviderTokenRequest")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// A provider an admin may set a bot user's credential for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BotCredentialProvider {
    /// Kept per instance, so every request names a `host`.
    Forgejo,
}

impl BotCredentialProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forgejo => "forgejo",
        }
    }
}

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SaveBotProviderTokenRequest {
    pub token: String,
    /// The instance, as a host or a URL, for a provider kept per instance.
    #[serde(default)]
    pub host: Option<String>,
}

impl std::fmt::Debug for SaveBotProviderTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveBotProviderTokenRequest")
            .field("host", &self.host)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Which instance a bot credential request is about, when the provider keeps
/// one per instance.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct BotProviderTokenQuery {
    #[serde(default)]
    pub host: Option<String>,
}

/// A bot user's credential for one provider.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BotProviderTokenStatusResponse {
    pub provider: BotCredentialProvider,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub connected: bool,
    /// `provider_tokens.auth_method`; `secret_ref` for a token set here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
}

/// Where to install a bot's webhook: one organization or one repository of an
/// instance, exactly one of the two.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstallBotHookRequest {
    /// The instance, as a host or a URL.
    pub host: String,
    #[serde(default)]
    pub organization: Option<String>,
    /// `owner/name`.
    #[serde(default)]
    pub repository: Option<String>,
    /// Where the instance reaches this backend; the frontend URL when absent.
    #[serde(default)]
    pub base_url: Option<String>,
}

/// The webhook a bot delivers through.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstallBotHookResponse {
    pub hook_id: u64,
    pub url: String,
    pub active: bool,
    /// `false` when a hook already delivered to `url`.
    pub created: bool,
    pub connection_id: String,
}

/// The instance whose bot a bot user becomes.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NameInstanceBotRequest {
    /// The instance, as a host or a URL.
    pub host: String,
}

/// The instance connection that now names the bot.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NameInstanceBotResponse {
    pub host: String,
    pub connection_id: String,
}

/// Which instance a Forgejo settings request is about.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct ForgejoHostQuery {
    /// The instance, as a host or a URL. Only its host is kept.
    pub host: String,
}

/// Every registered instance and every host the caller holds a credential for,
/// each carrying the caller's own connection to it.
///
/// Not an admin-only view that names a `client_id`: `GET /api/v1/admin/settings/apps`
/// owns that (`moatless_api_schemas::provider_apps::ProviderAppsResponse`).
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ForgejoConnectionsResponse {
    pub instances: Vec<ForgejoProviderTokenStatusResponse>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_requests_redact_secrets_from_debug_output() {
        // Paired with the plaintext rather than checked for the word "secret":
        // `client_secret` is a field name, and a redacted rendering still prints it.
        let values = [
            (
                format!(
                    "{:?}",
                    SaveGitHubProviderTokenRequest {
                        token: "github-plaintext".to_string(),
                    }
                ),
                "github-plaintext",
            ),
            (
                format!(
                    "{:?}",
                    SaveForgejoProviderTokenRequest {
                        base_url: "https://git.acme.dev".to_string(),
                        token: "forgejo-plaintext".to_string(),
                    }
                ),
                "forgejo-plaintext",
            ),
            (
                format!(
                    "{:?}",
                    SaveCodexAgentHarnessCredentialRequest {
                        auth_json: "codex-plaintext".to_string(),
                    }
                ),
                "codex-plaintext",
            ),
        ];

        for (value, plaintext) in values {
            assert!(value.contains("[REDACTED]"));
            assert!(!value.contains(plaintext));
        }
    }
}
