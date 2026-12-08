//! Secret request API types.

use serde::{Deserialize, Serialize};

use moatless_types::secret::{SecretKind, SecretLifetime, SecretScope};

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateSecretRequestRequest {
    pub key: String,
    /// `task` when absent: the value is given to this Task alone.
    #[serde(default)]
    pub scope: Option<SecretScope>,
    /// A user or global secret's kind, `env` when absent. A task secret has
    /// none.
    #[serde(default)]
    pub kind: Option<SecretKind>,
    /// A task secret's lifetime; `turn` when absent.
    #[serde(default)]
    pub lifetime: Option<SecretLifetime>,
    pub label: Option<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequestResponse {
    pub request_id: String,
    pub key: String,
    pub scope: SecretScope,
    pub kind: SecretKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<SecretLifetime>,
    pub label: String,
}
