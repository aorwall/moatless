//! Repository request/response types.

use serde::{Deserialize, Serialize};

use crate::repository::{RepositoryKind, SourceControlProviderKind};
use moatless_types::access_control::Scope;

// =============================================================================
// CreateRepositoryRequest
// =============================================================================

/// A repository is a connection to a git repo. Run-configuration lives on the
/// workspace, not here.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreateRepositoryRequest {
    pub name: String,
    pub kind: RepositoryKind,
    pub remote_url: Option<String>,
    pub default_branch: Option<String>,
    pub description: Option<String>,
    pub provider: Option<SourceControlProviderKind>,
    pub scope: Option<Scope>,
}

// =============================================================================
// UpdateRepositoryRequest
// =============================================================================

#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct UpdateRepositoryRequest {
    pub provider: Option<SourceControlProviderKind>,
    pub name: Option<String>,
    /// Change the repository's access scope (`global` or `user`); requires
    /// admin for `global`.
    ///
    /// Re-submitting `user` preserves the existing immutable owner; an
    /// ownerless repository cannot move to `user`.
    pub scope: Option<Scope>,
    pub remote_url: Option<String>,
    pub default_branch: Option<String>,
    pub description: Option<String>,
}

// =============================================================================
// RepositoryResponse
// =============================================================================

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct RepositoryResponse {
    #[serde(deserialize_with = "Option::deserialize")]
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub remote: Option<RepositoryRemoteResponse>,
    pub id: String,
    pub name: String,
    pub kind: RepositoryKind,
    pub default_branch: Option<String>,
    pub description: Option<String>,
    pub provider: Option<SourceControlProviderKind>,
    pub scope: Scope,
    pub owner_user_id: Option<String>,
    pub created_by: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

// =============================================================================
// BranchListResponse / BranchEntry
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct BranchListResponse {
    pub branches: Vec<BranchEntry>,
    pub default_branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct BranchEntry {
    pub name: String,
    pub is_default: bool,
}

/// Resolved facts about the repository's remote.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase", into = "RepositoryRemoteWire")]
pub struct RepositoryRemoteResponse {
    pub url: String,
    pub host_repo: Option<GitHostRepoResponse>,
}

/// [`RepositoryRemoteResponse`] as the API serializes it, plus a retired
/// `usesSsh: false`.
///
/// A `moat` CLI older than migration 0216 requires `usesSsh` and refuses the
/// whole repository response without it, which breaks `moat gh pr create`'s
/// repository lookup in pods and on users' machines.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryRemoteWire {
    url: String,
    uses_ssh: bool,
    host_repo: Option<GitHostRepoResponse>,
}

impl From<RepositoryRemoteResponse> for RepositoryRemoteWire {
    fn from(remote: RepositoryRemoteResponse) -> Self {
        Self {
            url: remote.url,
            uses_ssh: false,
            host_repo: remote.host_repo,
        }
    }
}

/// A repository's identity on its declared git host.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct GitHostRepoResponse {
    pub provider: SourceControlProviderKind,
    pub host: String,
    pub owner: String,
    pub name: String,
}

#[cfg(test)]
mod tests {
    use crate::schemas::workspace::{ResourceConfig, StorageMedium};

    use super::*;

    /// `RepositoryRemoteResponse` as a CLI built before 0216 reads it.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[expect(dead_code, reason = "only deserialization is under test")]
    struct OldRepositoryRemote {
        url: String,
        uses_ssh: bool,
        host_repo: Option<GitHostRepoResponse>,
    }

    #[test]
    fn a_cli_from_before_0216_still_reads_the_remote() {
        let remote = RepositoryRemoteResponse {
            url: "https://github.com/acme/api.git".to_string(),
            host_repo: Some(GitHostRepoResponse {
                provider: SourceControlProviderKind::Github,
                host: "github.com".to_string(),
                owner: "acme".to_string(),
                name: "api".to_string(),
            }),
        };
        let json = serde_json::to_string(&remote).unwrap();
        let old: OldRepositoryRemote = serde_json::from_str(&json).unwrap();
        assert!(!old.uses_ssh);
        let current: RepositoryRemoteResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(current.url, remote.url);
    }

    #[test]
    fn resource_config_serializes_storage_switches_as_camel_case() {
        let cfg = ResourceConfig {
            pvc_enabled: Some(true),
            s3_enabled: Some(true),
            ..Default::default()
        };
        let value = serde_json::to_value(&cfg).expect("serialize ResourceConfig");
        assert_eq!(value.get("pvcEnabled"), Some(&serde_json::json!(true)));
        assert_eq!(value.get("s3Enabled"), Some(&serde_json::json!(true)));
        assert!(
            value.get("pvc_enabled").is_none() && value.get("s3_enabled").is_none(),
            "snake_case keys must not be emitted"
        );
    }

    #[test]
    fn resource_config_omits_unset_storage_switches() {
        let value = serde_json::to_value(ResourceConfig::default()).expect("serialize");
        assert!(
            value.get("pvcEnabled").is_none() && value.get("s3Enabled").is_none(),
            "unset switches must be omitted so they fall back to the deployment default"
        );
    }

    #[test]
    fn resource_config_serializes_docker_storage_as_camel_case() {
        let cfg = ResourceConfig {
            docker_storage: Some("50Gi".to_string()),
            docker_storage_mode: Some(StorageMedium::Node),
            ..Default::default()
        };
        let value = serde_json::to_value(&cfg).expect("serialize ResourceConfig");
        assert_eq!(value.get("dockerStorage"), Some(&serde_json::json!("50Gi")));
        assert_eq!(
            value.get("dockerStorageMode"),
            Some(&serde_json::json!("node"))
        );
        assert!(
            value.get("docker_storage").is_none(),
            "snake_case key must not be emitted"
        );
        assert!(
            value.get("docker_storage_mode").is_none(),
            "snake_case key must not be emitted"
        );
    }

    #[test]
    fn resource_config_deserializes_camel_case_docker_storage() {
        let cfg: ResourceConfig =
            serde_json::from_value(serde_json::json!({ "dockerStorage": "50Gi" }))
                .expect("deserialize ResourceConfig");
        assert_eq!(cfg.docker_storage.as_deref(), Some("50Gi"));
    }

    #[test]
    fn resource_config_deserializes_camel_case_docker_storage_mode() {
        let cfg: ResourceConfig =
            serde_json::from_value(serde_json::json!({ "dockerStorageMode": "emptyDir" }))
                .expect("deserialize ResourceConfig");
        assert_eq!(cfg.docker_storage_mode, Some(StorageMedium::EmptyDir));
    }

    /// The medium is a closed set, so an unrecognised spelling is rejected at
    /// the API rather than silently falling back to the default backend.
    #[test]
    fn resource_config_rejects_an_unknown_docker_storage_mode() {
        for mode in ["tmpfs", "NODE", "emptydir"] {
            assert!(
                serde_json::from_value::<ResourceConfig>(
                    serde_json::json!({ "dockerStorageMode": mode })
                )
                .is_err(),
                "{mode} must be rejected"
            );
        }
    }

    #[test]
    fn resource_config_deserializes_camel_case_storage_switches() {
        let cfg: ResourceConfig =
            serde_json::from_value(serde_json::json!({ "pvcEnabled": true, "s3Enabled": false }))
                .expect("deserialize ResourceConfig");
        assert_eq!(cfg.pvc_enabled, Some(true));
        assert_eq!(cfg.s3_enabled, Some(false));
    }

    /// A repo config written against the removed `storageMode` field must still
    /// load — the switches then fall back to the deployment default rather than
    /// the whole workspace config failing to parse.
    #[test]
    fn resource_config_ignores_a_stale_storage_mode() {
        let cfg: ResourceConfig =
            serde_json::from_value(serde_json::json!({ "storageMode": "ephemeral" }))
                .expect("a stale storageMode must not fail deserialization");
        assert_eq!(cfg.pvc_enabled, None);
        assert_eq!(cfg.s3_enabled, None);
    }
}

/// One repository an owner holds, as its host lists it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct OwnerRepositoryResponse {
    pub name: String,
    pub html_url: String,
    /// Archived or disabled.
    pub archived: bool,
    pub default_branch: Option<String>,
    pub description: Option<String>,
}

/// Every repository an owner holds, as far as the caller's credential lists.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct OwnerRepositoriesResponse {
    pub repositories: Vec<OwnerRepositoryResponse>,
    /// `false` when only the public repositories could be listed.
    pub complete: bool,
}
