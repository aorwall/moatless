//! A Workspace's identity, and input that may name one.

use serde::{Deserialize, Serialize};

/// A Workspace's id: `ws_<key>` for a declared Workspace. Never its name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct WorkspaceId(String);

impl WorkspaceId {
    /// An id read from storage, the wire or the catalog, kept as it is.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id of the Workspace declared under `key`.
    pub fn declared(key: &str) -> Self {
        Self(format!("ws_{key}"))
    }

    /// The id of the default Workspace derived from `repository_id`.
    pub fn default_for(repository_id: &str) -> Self {
        Self(format!("ws_repo_{repository_id}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Input that may name or identify a Workspace, which the server resolves to
/// a [`WorkspaceId`] once, at the boundary that received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceRef {
    Id(WorkspaceId),
    /// A declared key or a display name.
    Name(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_id_prefixes_the_key() {
        assert_eq!(
            WorkspaceId::declared("prod-observability").as_str(),
            "ws_prod-observability"
        );
    }

    #[test]
    fn a_default_id_prefixes_the_repository_id() {
        assert_eq!(WorkspaceId::default_for("r1").as_str(), "ws_repo_r1");
    }

    #[test]
    fn serializes_as_the_bare_string() {
        let id = WorkspaceId::declared("a");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"ws_a\"");
        assert_eq!(serde_json::from_str::<WorkspaceId>("\"ws_a\"").unwrap(), id);
    }
}
