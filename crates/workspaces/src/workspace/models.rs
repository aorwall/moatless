//! The workspace vocabulary a caller reaches through this module.
//!
//! The domain types live in `moatless_workspace_types::workspace`.

/// The workspace vocabulary a caller reaches through this module.
pub use moatless_workspace_types::workspace::{
    LanguageServer, ResourceConfig, ScriptConfig, Workspace, WorkspaceIcon, WorkspaceKind,
    WorkspaceRepo, WorkspaceSource,
};

/// A workspace in a widened listing, and whether the caller may actually
/// read it.
///
/// Unions what the read rule admits with what a thing the caller may see
/// merely references; the second half renders a group, not a grant.
#[derive(Debug, Clone)]
pub struct ListedWorkspace {
    pub workspace: Workspace,
    pub readable: bool,
    /// Where each repository sits in a sandbox, primary first; empty for the
    /// widened half, which may not read the Workspace's configuration.
    pub checkouts: Vec<PlacedCheckout>,
}

/// One repository a Workspace places, at the directory a sandbox clones it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedCheckout {
    pub repository_id: String,
    /// The repository's own name.
    pub name: String,
    /// The directory under `WORKSPACE_DIR`, from
    /// [`moatless_workspace_types::workspace::checkout_mount_names`].
    pub mount_name: String,
    pub remote_url: String,
    pub is_primary: bool,
}

/// A placement row with its repository's fields, before mount names are given.
#[derive(sqlx::FromRow, Debug, Clone)]
pub struct CheckoutPlacementRow {
    pub workspace_id: String,
    pub repository_id: String,
    pub repository_name: String,
    pub remote_url: String,
    pub mount_name: Option<String>,
    pub is_primary: bool,
}
