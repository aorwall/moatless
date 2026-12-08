//! Secret API request and response DTOs.

#[cfg(test)]
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::models::SecretRecord;
use moatless_api_schemas::enums::Scope;
use moatless_types::secret::{SecretKind, SecretSource};

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretMetadataResponse {
    pub id: String,
    pub scope: Scope,
    pub owner_user_id: Option<String>,
    pub key: String,
    pub kind: SecretKind,
    pub provider: Option<String>,
    pub source: SecretSource,
    pub enabled: bool,
    pub version: i32,
    pub updated_at: String,
    pub last_used_at: Option<String>,
    /// The hosts a network secret stored before route secrets was bound to;
    /// empty for a plain secret. No sandbox reads a secret that has them.
    pub allowed_hosts: Vec<String>,
    /// True iff [`Self::allowed_hosts`] is set: a network secret that no
    /// longer reaches a sandbox or the gateway, kept until its owner deletes it.
    pub unused_network_secret: bool,
}

impl TryFrom<SecretRecord> for SecretMetadataResponse {
    type Error = String;

    fn try_from(record: SecretRecord) -> Result<Self, Self::Error> {
        let source = record.source();
        let unused_network_secret = record.is_network();
        Ok(Self {
            id: record.id,
            scope: Scope::try_from(record.scope.as_str())?,
            owner_user_id: record.owner_user_id,
            key: record.key,
            kind: SecretKind::try_from(record.kind.as_str())?,
            provider: record.provider,
            source,
            enabled: record.enabled,
            version: record.version,
            updated_at: record.updated_at.to_rfc3339(),
            last_used_at: record.last_used_at.map(|dt| dt.to_rfc3339()),
            unused_network_secret,
            allowed_hosts: record.allowed_hosts,
        })
    }
}

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct ListSecretsQuery {
    pub scope: Option<Scope>,
}

#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PutSecretRequest {
    pub scope: Option<Scope>,
    pub key: String,
    pub kind: SecretKind,
    pub provider: Option<String>,
    pub value: Option<String>,
    pub external_ref: Option<String>,
    /// Retired with host binding: read only so [`Self::binds`] can refuse it.
    #[serde(default)]
    #[schema(ignore)]
    pub allowed_hosts: Option<Vec<String>>,
    /// As [`Self::allowed_hosts`].
    #[serde(default)]
    #[schema(ignore)]
    pub allowed_methods: Option<Vec<String>>,
    /// As [`Self::allowed_hosts`].
    #[serde(default)]
    #[schema(ignore)]
    pub allowed_paths: Option<Vec<String>>,
}

impl std::fmt::Debug for PutSecretRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PutSecretRequest")
            .field("scope", &self.scope)
            .field("key", &self.key)
            .field("kind", &self.kind)
            .field("provider", &self.provider)
            .field("value", &self.value.as_ref().map(|_| "[REDACTED]"))
            .field("external_ref", &self.external_ref)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_methods", &self.allowed_methods)
            .field("allowed_paths", &self.allowed_paths)
            .finish()
    }
}

#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchSecretRequest {
    pub kind: Option<SecretKind>,
    pub provider: Option<String>,
    pub value: Option<String>,
    pub external_ref: Option<String>,
    /// Toggle the secret active/inactive without touching its value.
    pub enabled: Option<bool>,
    /// Retired with host binding: read only so [`Self::binds`] can refuse it.
    #[serde(default)]
    #[schema(ignore)]
    pub allowed_hosts: Option<Vec<String>>,
    /// As [`Self::allowed_hosts`].
    #[serde(default)]
    #[schema(ignore)]
    pub allowed_methods: Option<Vec<String>>,
    /// As [`Self::allowed_hosts`].
    #[serde(default)]
    #[schema(ignore)]
    pub allowed_paths: Option<Vec<String>>,
}

impl std::fmt::Debug for PatchSecretRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PatchSecretRequest")
            .field("kind", &self.kind)
            .field("provider", &self.provider)
            .field("value", &self.value.as_ref().map(|_| "[REDACTED]"))
            .field("external_ref", &self.external_ref)
            .field("enabled", &self.enabled)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_methods", &self.allowed_methods)
            .field("allowed_paths", &self.allowed_paths)
            .finish()
    }
}

fn binds_a_host(fields: [&Option<Vec<String>>; 3]) -> bool {
    fields
        .into_iter()
        .any(|field| field.as_ref().is_some_and(|values| !values.is_empty()))
}

impl PutSecretRequest {
    /// True iff a client older than route secrets names a host, method or
    /// path, which the write refuses with a 400 naming what replaced binding,
    /// rather than silently storing a plain secret.
    pub fn binds(&self) -> bool {
        binds_a_host([
            &self.allowed_hosts,
            &self.allowed_methods,
            &self.allowed_paths,
        ])
    }
}

impl PatchSecretRequest {
    /// As [`PutSecretRequest::binds`].
    pub fn binds(&self) -> bool {
        binds_a_host([
            &self.allowed_hosts,
            &self.allowed_methods,
            &self.allowed_paths,
        ])
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretMutationResponse {
    pub secret: SecretMetadataResponse,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_request_debug_redacts_secret_value() {
        let req = PutSecretRequest {
            scope: Some(Scope::User),
            key: "STRIPE_SECRET_KEY".to_string(),
            kind: SecretKind::Env,
            provider: None,
            value: Some("sk_live_secret".to_string()),
            external_ref: None,
            allowed_hosts: None,
            allowed_methods: None,
            allowed_paths: None,
        };

        let debug = format!("{req:?}");
        assert!(!debug.contains("sk_live_secret"));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn metadata_response_serializes_without_value_field() {
        use moatless_types::secret::SecretSource;
        let resp = SecretMetadataResponse {
            id: "id".to_string(),
            scope: Scope::User,
            owner_user_id: Some("u1".to_string()),
            key: "STRIPE_SECRET_KEY".to_string(),
            kind: SecretKind::Env,
            provider: None,
            source: SecretSource::InlineEncrypted,
            enabled: true,
            version: 1,
            updated_at: Utc::now().to_rfc3339(),
            last_used_at: None,
            allowed_hosts: Vec::new(),
            unused_network_secret: false,
        };

        let json = serde_json::to_value(resp).unwrap();
        assert!(json.get("value").is_none());
        assert!(json.get("valueCiphertext").is_none());
        assert!(json.get("externalRef").is_none());
    }

    #[test]
    fn a_request_naming_hosts_methods_or_paths_binds() {
        let binds = |json: serde_json::Value| {
            serde_json::from_value::<PatchSecretRequest>(json)
                .unwrap()
                .binds()
        };
        assert!(binds(
            serde_json::json!({"allowedHosts": ["api.linear.app"]})
        ));
        assert!(binds(serde_json::json!({"allowedMethods": ["GET"]})));
        assert!(binds(serde_json::json!({"allowedPaths": ["/v1"]})));
        assert!(!binds(
            serde_json::json!({"allowedHosts": [], "allowedPaths": null})
        ));
        assert!(!binds(serde_json::json!({"value": "v"})));
    }
}

/// A task secret as its own Task's sandbox lists it. Never holds the value.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskSecretMetadata {
    pub key: String,
    pub lifetime: moatless_types::secret::SecretLifetime,
    pub uses: i32,
    /// The Turn that first used it; `None` while unused.
    pub first_used_turn: Option<i32>,
    pub updated_at: String,
}
