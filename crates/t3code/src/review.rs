//! The diff-panel half of the T3 compatibility module.
//!
//! The panel reads a conversation's changes in two scopes — uncommitted, and
//! committed since the branch left its base — across three wire calls
//! (`review.getDiffPreview`, `vcs.listRefs`, `subscribeVcsStatus`), all
//! addressed by [`super::workspace`]'s `cwd` and answered from the Sandbox.
//!
//! It does not carry a *turn checkpoint*: Moatless records no per-turn worktree
//! snapshot, so `projection::checkpoints` reports no `files` there.

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::dao::{Conversation, ConversationDao};
use super::nominal_path;
use super::ports::{
    BoundPullRequest, BoundPullRequestSource, BranchListError, RepositoryBranchSource, is_draft,
    primary_pull_request, t3_pr_state,
};
use super::workspace::{self, WorkspaceAccessError};
use crate::pull_request_review::{PullRequestTarget, merge_queue_json};
use crate::task_folders;
use crate::workspace_listing::WorkspaceListing;
use moatless_ports::sandbox::SandboxError;
use moatless_types::access_control::ScopeContext;
use moatless_workspace_types::schemas::repository::{BranchEntry, BranchListResponse};
use sandbox_proto::client::{SandboxConnector, classify_grpc_error};
use sandbox_proto::{
    GetGitDiffPreviewResponse, GetGitStatusResponse, GitDiffFile, GitDiffFilePatch, GitDiffScope,
    GitFileChange, ListGitRefsResponse,
};

/// How many refs one page carries when the client does not say, matching the
/// reference server's default.
const DEFAULT_REF_LIMIT: usize = 100;

/// The most files one read may name, as the contract bounds `files`.
const FILE_GROUP_LIMIT: usize = 32;

/// The contract's `ReviewDiffPreviewInput`, past its `cwd` and as far as it is
/// read.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffPreviewInput {
    pub base_ref: Option<String>,
    pub ignore_whitespace: Option<bool>,
    /// Whether the client can ask for a source's patches file by file.
    pub metadata_only: Option<bool>,
    pub file: Option<DiffFileInput>,
    pub files: Option<Vec<DiffFileInput>>,
}

/// One file of a [`diff_preview`] source. No `previousPath`: a rename is listed
/// as a deletion and an addition.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffFileInput {
    pub path: Option<String>,
    pub source_kind: Option<String>,
}

impl DiffPreviewInput {
    fn base_ref(&self) -> Option<String> {
        self.base_ref
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .map(str::to_string)
    }
}

fn refused(detail: &str) -> WorkspaceAccessError {
    WorkspaceAccessError::Sandbox(SandboxError::BadRequest(detail.to_string()))
}

/// The contract's `review.getDiffPreview`: both diff scopes of one
/// conversation, or the patches of the files the input names.
pub async fn diff_preview(
    conversations: &dyn ConversationDao,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    cwd: &str,
    input: &DiffPreviewInput,
) -> Result<Value, WorkspaceAccessError> {
    let group = FileGroup::from_input(input)?;
    let checkout = workspace::addressed_checkout(conversations, viewer, cwd).await?;
    let client = sandboxes
        .sandbox_client(&checkout.task_id)
        .await
        .map_err(workspace::sandbox_access)?;
    let ignore_whitespace = input.ignore_whitespace.unwrap_or(false);
    let sources = if let Some(group) = group {
        let read = client
            .get_git_diff_file_patches(sandbox_proto::GetGitDiffFilePatchesRequest {
                scope: group.scope.into(),
                base_ref: match group.scope {
                    GitDiffScope::Branch => input.base_ref(),
                    _ => None,
                },
                ignore_whitespace,
                paths: group.paths.clone(),
                task_id: Some(checkout.task_id.clone()),
                repository: checkout.repository.clone(),
            })
            .await
            .map_err(|status| {
                workspace::sandbox_access(classify_grpc_error(status, "get_git_diff_file_patches"))
            })?;
        file_sources(&group, read.patches, input.base_ref())
    } else {
        let preview = client
            .get_git_diff_preview_for_task(sandbox_proto::GetGitDiffPreviewRequest {
                base_ref: input.base_ref(),
                ignore_whitespace,
                task_id: Some(checkout.task_id.clone()),
                repository: checkout.repository.clone(),
                list_cut_files: input.metadata_only.unwrap_or(false),
            })
            .await
            .map_err(|status| {
                workspace::sandbox_access(classify_grpc_error(status, "get_git_diff_preview"))
            })?;
        sources(&preview)
    };

    Ok(json!({
        "cwd": cwd,
        "generatedAt": now_rfc3339(),
        "sources": sources,
    }))
}

/// The files one [`diff_preview`] input names, all of one scope.
#[derive(Debug)]
struct FileGroup {
    scope: GitDiffScope,
    paths: Vec<String>,
}

impl FileGroup {
    fn from_input(input: &DiffPreviewInput) -> Result<Option<Self>, WorkspaceAccessError> {
        let files = match (&input.files, &input.file) {
            (Some(files), _) => files.as_slice(),
            (None, Some(file)) => std::slice::from_ref(file),
            (None, None) => return Ok(None),
        };
        if files.is_empty() || files.len() > FILE_GROUP_LIMIT {
            return Err(refused("A read names between 1 and 32 files."));
        }
        let scope = match files[0].source_kind.as_deref() {
            Some("working-tree") => GitDiffScope::WorkingTree,
            Some("branch-range") => GitDiffScope::Branch,
            _ => {
                return Err(refused(
                    "Only files of the working tree and branch range can be read.",
                ));
            }
        };
        if files
            .iter()
            .any(|file| file.source_kind != files[0].source_kind)
        {
            return Err(refused("The files of one read belong to one comparison."));
        }
        let paths = files
            .iter()
            .map(|file| file.path.clone().filter(|path| !path.is_empty()))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| refused("A file read needs a path."))?;
        Ok(Some(Self { scope, paths }))
    }
}

/// One source per file `patches` answered, in place of the scope's own.
///
/// A client matches a source to its file by its one `files` entry, and asks
/// again for a file with none. A file read alone with no answer is unchanged,
/// and says so with an empty source, which a client does not retry.
fn file_sources(
    group: &FileGroup,
    patches: Vec<GitDiffFilePatch>,
    base_ref: Option<String>,
) -> Value {
    let source = |diff: &str, truncated: bool, files: Vec<Value>| {
        let (kind, title, base_ref) = match group.scope {
            GitDiffScope::Branch => (
                "branch-range",
                branch_title(base_ref.as_deref()),
                nullable(base_ref.clone()),
            ),
            _ => ("working-tree", WORKING_TREE_TITLE.into(), json!("HEAD")),
        };
        json!({
            "id": kind,
            "kind": kind,
            "title": title,
            "baseRef": base_ref,
            "headRef": Value::Null,
            "diff": diff,
            "diffHash": sha256_hex(diff),
            "truncated": truncated,
            "files": files,
        })
    };
    let answered: Vec<Value> = patches
        .iter()
        .filter_map(|patch| {
            let file = patch.file.as_ref()?;
            Some(source(&patch.diff, patch.truncated, vec![file_stat(file)]))
        })
        .collect();
    if answered.is_empty() && group.paths.len() == 1 {
        return json!([source("", false, Vec::new())]);
    }
    Value::Array(answered)
}

/// The contract's `ReviewDiffFileStat`.
fn file_stat(file: &GitDiffFile) -> Value {
    let mut stat = json!({
        "path": file.path,
        "previousPath": Value::Null,
        "changeType": match file.change() {
            GitFileChange::New => "new",
            GitFileChange::Deleted => "deleted",
            _ => "change",
        },
        "additions": file.additions,
        "deletions": file.deletions,
    });
    // `optionalKey`: a `null` would fail the client's decode.
    if !file.fingerprint.is_empty() {
        stat["fingerprint"] = json!(file.fingerprint);
    }
    stat
}

/// The contract's `ReviewDiffFileContentsInput`, past its `cwd`. Optional
/// throughout so a malformed request gets [`diff_file_contents`]'s typed
/// refusal rather than a decode Die.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffFileContentsInput {
    pub source_kind: Option<String>,
    pub change_type: Option<String>,
    pub base_ref: Option<String>,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
}

/// Both sides of one file of a [`diff_preview`] source, whole
/// (`review.getDiffFileContents`).
///
/// A `commit` source is refused: [`sources`] never offers one. The working
/// tree's `baseRef` is always `HEAD`, so only the branch range sends its own.
pub async fn diff_file_contents(
    conversations: &dyn ConversationDao,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    cwd: &str,
    input: &DiffFileContentsInput,
) -> Result<Value, WorkspaceAccessError> {
    let scope = match input.source_kind.as_deref() {
        Some("working-tree") => GitDiffScope::WorkingTree,
        Some("branch-range") => GitDiffScope::Branch,
        _ => {
            return Err(refused(
                "Only the working tree and branch range can be expanded.",
            ));
        }
    };
    let nonblank = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
    let (Some(old_path), Some(new_path)) = (nonblank(&input.old_path), nonblank(&input.new_path))
    else {
        return Err(refused("A file read needs an oldPath and a newPath."));
    };
    let change_type = input.change_type.as_deref();
    let base_ref = match scope {
        GitDiffScope::Branch => nonblank(&input.base_ref).map(|base| base.trim().to_string()),
        _ => None,
    };

    let checkout = workspace::addressed_checkout(conversations, viewer, cwd).await?;
    let contents = sandboxes
        .sandbox_client(&checkout.task_id)
        .await
        .map_err(workspace::sandbox_access)?
        .get_git_diff_file_contents(sandbox_proto::GetGitDiffFileContentsRequest {
            scope: scope.into(),
            base_ref,
            old_path,
            new_path,
            added: change_type == Some("new"),
            deleted: change_type == Some("deleted"),
            task_id: Some(checkout.task_id.clone()),
            repository: checkout.repository.clone(),
        })
        .await
        .map_err(|status| {
            workspace::sandbox_access(classify_grpc_error(status, "get_git_diff_file_contents"))
        })?;
    Ok(json!({
        "oldContents": contents.old_contents,
        "newContents": contents.new_contents,
    }))
}

/// The two sources the panel's scope selector switches between.
///
/// Both are always present, patch or no patch — the selector reads its options
/// off this list, and an empty scope that vanished would be one a person cannot
/// switch back to.
fn sources(preview: &GetGitDiffPreviewResponse) -> Value {
    let base_ref = single_value(preview.ranges.iter().map(|range| range.base_ref.as_str()));
    let head_ref = single_value(preview.ranges.iter().map(|range| range.head_ref.as_str()));
    let mut working_tree = json!({
        "id": "working-tree",
        "kind": "working-tree",
        "title": WORKING_TREE_TITLE,
        "baseRef": "HEAD",
        "headRef": Value::Null,
        "diff": preview.working_tree_diff,
        "diffHash": sha256_hex(&preview.working_tree_diff),
        "truncated": preview.working_tree_truncated,
    });
    defer_patches(&mut working_tree, &preview.working_tree_files);
    let mut branch = json!({
        "id": "branch-range",
        "kind": "branch-range",
        "title": branch_title(base_ref.as_deref()),
        "baseRef": nullable(base_ref),
        "headRef": nullable(head_ref),
        "diff": preview.branch_diff,
        "diffHash": sha256_hex(&preview.branch_diff),
        "truncated": preview.branch_truncated,
    });
    defer_patches(&mut branch, &preview.branch_files);
    json!([working_tree, branch])
}

/// Name `source`'s files, for the client to ask for their patches. Leaves alone
/// a source the Sandbox listed no files for, whose patch is all here.
fn defer_patches(source: &mut Value, files: &[GitDiffFile]) {
    if files.is_empty() {
        return;
    }
    let files = Value::Array(files.iter().map(file_stat).collect());
    source["diffHash"] = json!(sha256_hex(&files.to_string()));
    source["files"] = files;
    source["patchesDeferred"] = json!(true);
}

const WORKING_TREE_TITLE: &str = "Dirty worktree";

fn branch_title(base_ref: Option<&str>) -> String {
    match base_ref {
        Some(base) => format!("Against {base}"),
        None => "Against base branch".to_string(),
    }
}

/// The one value every repository in the workspace agreed on, if they did.
///
/// The contract carries one ref name per source; naming one repository's branch
/// would put a ref in the header most of the patch wasn't taken against, so
/// disagreement (or no repository at all) answers with nothing.
fn single_value<'a>(values: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut agreed: Option<&str> = None;
    for value in values {
        if value.is_empty() {
            return None;
        }
        match agreed {
            Some(existing) if existing != value => return None,
            _ => agreed = Some(value),
        }
    }
    agreed.map(str::to_string)
}

fn nullable(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

/// The SHA-256 of `content`, which a client compares to tell one version of it
/// from the next.
pub(crate) fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The primary repository's branches, in the shape the contract's
/// `vcs.listRefs` returns.
///
/// Filtering, ordering and paging happen here, not in the Sandbox: it reads a
/// repository's refs in one pass, and every knob the contract offers is a view
/// over that one list.
pub async fn list_refs(
    conversations: &dyn ConversationDao,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    request: &RefRequest<'_>,
) -> Result<Value, WorkspaceAccessError> {
    let checkout = workspace::addressed_checkout(conversations, viewer, request.cwd).await?;
    let client = sandboxes
        .sandbox_client(&checkout.task_id)
        .await
        .map_err(workspace::sandbox_access)?;
    let listing = client
        .list_git_refs_for_task(Some(&checkout.task_id), checkout.repository.as_deref())
        .await
        .map_err(|status| {
            workspace::sandbox_access(classify_grpc_error(status, "list_git_refs"))
        })?;

    Ok(ref_page(&listing, request))
}

/// What a conversation with no Sandbox to ask has to offer.
///
/// The client polls this in the background for every conversation it holds, so
/// "no repository reachable" is answered, not failed — a failure retries on a
/// schedule and surfaces where nothing went wrong.
pub fn no_refs() -> Value {
    json!({
        "refs": [],
        "isRepo": false,
        "hasPrimaryRemote": false,
        "nextCursor": Value::Null,
        "totalCount": 0,
    })
}

/// Whether a failed ref listing should answer [`no_refs`] rather than fail.
///
/// The bar is whether telling the person would help: an absent/stopped/too-old
/// Sandbox is a state of the conversation and is quieted, but a refusing
/// Sandbox or unreachable database is this deployment failing and must surface,
/// not hide behind an empty list.
pub fn refs_are_quiet(error: &WorkspaceAccessError) -> bool {
    matches!(
        error,
        WorkspaceAccessError::NoWorktree
            | WorkspaceAccessError::Unaddressable
            | WorkspaceAccessError::NotRunning(_)
            | WorkspaceAccessError::Sandbox(SandboxError::Unsupported { .. })
    )
}

/// One `vcs.listRefs` request, as this surface reads it.
pub struct RefRequest<'a> {
    pub cwd: &'a str,
    /// Case-insensitive substring the ref's name must contain.
    pub query: Option<String>,
    pub cursor: usize,
    pub limit: usize,
    /// Whether a remote ref is offered beside the local branch of the same
    /// name. The panel wants both, so it can show a branch and its upstream as
    /// one choice; a plain branch list wants one row per branch.
    pub include_matching_remote_refs: bool,
    pub ref_kind: RefKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefKind {
    All,
    Local,
    Remote,
}

impl RefKind {
    fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("local") => Self::Local,
            Some("remote") => Self::Remote,
            _ => Self::All,
        }
    }
}

/// The contract's `VcsListRefsInput`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VcsListRefsInput {
    /// Optional here so that a request without one is answered with no refs
    /// rather than refused by the decode.
    pub(crate) cwd: Option<String>,
    query: Option<String>,
    cursor: Option<u64>,
    limit: Option<u64>,
    include_matching_remote_refs: Option<bool>,
    ref_kind: Option<String>,
}

impl<'a> RefRequest<'a> {
    /// Read one off the wire, with the contract's own defaults for what it
    /// leaves out.
    pub(crate) fn from_input(cwd: &'a str, input: &VcsListRefsInput) -> Self {
        Self {
            cwd,
            query: input
                .query
                .as_deref()
                .map(str::trim)
                .filter(|query| !query.is_empty())
                .map(str::to_string),
            cursor: input.cursor.unwrap_or(0).try_into().unwrap_or(usize::MAX),
            limit: input
                .limit
                .and_then(|limit| usize::try_from(limit).ok())
                .filter(|limit| *limit > 0)
                .unwrap_or(DEFAULT_REF_LIMIT),
            include_matching_remote_refs: input.include_matching_remote_refs.unwrap_or(false),
            ref_kind: RefKind::from_wire(input.ref_kind.as_deref()),
        }
    }
}

/// One page of refs, as the contract's result.
fn ref_page(listing: &ListGitRefsResponse, request: &RefRequest<'_>) -> Value {
    let local_names: std::collections::HashSet<&str> = listing
        .refs
        .iter()
        .filter(|reference| !reference.is_remote)
        .map(|reference| reference.name.as_str())
        .collect();

    let mut matching: Vec<&sandbox_proto::GitRef> = listing
        .refs
        .iter()
        .filter(|reference| match request.ref_kind {
            RefKind::All => true,
            RefKind::Local => !reference.is_remote,
            RefKind::Remote => reference.is_remote,
        })
        .filter(|reference| {
            request.include_matching_remote_refs || !shadows_a_local_branch(reference, &local_names)
        })
        .filter(|reference| match request.query.as_deref() {
            Some(query) => reference
                .name
                .to_lowercase()
                .contains(&query.to_lowercase()),
            None => true,
        })
        .collect();
    // The checked-out branch and the default one belong on the first page even
    // when the default exists only as `origin/<default>`, which would otherwise
    // sort after every local ref.
    matching.sort_by_key(
        |reference| match (reference.current, reference.is_default) {
            (true, _) => 0,
            (_, true) => 1,
            _ => 2,
        },
    );

    let total_count = matching.len();
    let page: Vec<Value> = matching
        .into_iter()
        .skip(request.cursor)
        .take(request.limit)
        .map(|reference| {
            json!({
                "name": reference.name,
                "isRemote": reference.is_remote,
                "remoteName": reference.remote_name,
                "current": reference.current,
                "isDefault": reference.is_default,
                // A Sandbox holds one checkout and no linked worktrees, so a
                // ref is never checked out anywhere but where it says.
                "worktreePath": Value::Null,
            })
        })
        .collect();
    let next_cursor = match request.cursor.saturating_add(page.len()) {
        reached if reached < total_count => json!(reached),
        _ => Value::Null,
    };

    json!({
        "refs": page,
        "isRepo": listing.is_repo,
        "hasPrimaryRemote": listing.has_primary_remote,
        "nextCursor": next_cursor,
        "totalCount": total_count,
    })
}

/// Whether this remote ref is the same branch as one already listed locally.
///
/// Only `origin` is folded away: a second remote's `main` is a different branch
/// from the local one, and hiding it would leave no way to diff against it.
fn shadows_a_local_branch(
    reference: &sandbox_proto::GitRef,
    local_names: &std::collections::HashSet<&str>,
) -> bool {
    if !reference.is_remote || reference.remote_name != "origin" {
        return false;
    }
    reference
        .name
        .strip_prefix("origin/")
        .is_some_and(|branch| local_names.contains(branch))
}

/// The branches of a draft thread's workspace, in the shape `vcs.listRefs`
/// returns.
///
/// A draft thread has no Sandbox, so it reads branches from the git host via
/// the project root instead of a checkout; an unreadable project root
/// answers as an empty list.
pub async fn workspace_branches(
    workspaces: &dyn WorkspaceListing,
    branches: &dyn RepositoryBranchSource,
    viewer: &ScopeContext,
    cwd: &str,
    request: &RefRequest<'_>,
) -> Result<Value, BranchListError> {
    let workspace_id =
        nominal_path::workspace_id_from_project_root(cwd).ok_or(BranchListError::None)?;
    let Some(repository_id) = workspaces
        .primary_repository(viewer, workspace_id)
        .await
        .map_err(|e| {
            BranchListError::Failed(moatless_types::store::StoreError::with_source(
                format!("read the primary repository of workspace {workspace_id}"),
                e,
            ))
        })?
    else {
        return Err(BranchListError::None);
    };
    let response = branches.list_branches(viewer, &repository_id).await?;
    Ok(branch_ref_page(&response, request))
}

/// One page of a repository's branches, as the contract's `vcs.listRefs`
/// result.
///
/// Every knob is a view over the host's one-pass list, like [`ref_page`]
/// over a Sandbox's refs; none is `current` or has `worktreePath` since none
/// has a checkout. [`list_branches`] already returns the default first.
fn branch_ref_page(response: &BranchListResponse, request: &RefRequest<'_>) -> Value {
    // A host branch is a plain branch, not a remote-tracking ref, so a request
    // narrowed to remote refs has nothing to answer with.
    let matching: Vec<&BranchEntry> = if request.ref_kind == RefKind::Remote {
        Vec::new()
    } else {
        response
            .branches
            .iter()
            .filter(|branch| match request.query.as_deref() {
                Some(query) => branch.name.to_lowercase().contains(&query.to_lowercase()),
                None => true,
            })
            .collect()
    };

    let total_count = matching.len();
    let page: Vec<Value> = matching
        .into_iter()
        .skip(request.cursor)
        .take(request.limit)
        .map(|branch| {
            json!({
                "name": branch.name,
                "isRemote": false,
                "remoteName": Value::Null,
                "current": false,
                "isDefault": branch.is_default,
                "worktreePath": Value::Null,
            })
        })
        .collect();
    let next_cursor = match request.cursor.saturating_add(page.len()) {
        reached if reached < total_count => json!(reached),
        _ => Value::Null,
    };

    json!({
        "refs": page,
        "isRepo": true,
        "hasPrimaryRemote": true,
        "nextCursor": next_cursor,
        "totalCount": total_count,
    })
}

/// The primary repository's branch state, as the contract's status snapshot.
pub async fn status(
    conversations: &dyn ConversationDao,
    workspaces: &dyn WorkspaceListing,
    sandboxes: &dyn SandboxConnector,
    pull_requests: &dyn BoundPullRequestSource,
    viewer: &ScopeContext,
    cwd: &str,
) -> Result<Value, WorkspaceAccessError> {
    let reads = StatusReads {
        conversations,
        workspaces,
        sandboxes,
        pull_requests,
    };
    let (status, bound) = read_status(&reads, viewer, cwd).await?;
    Ok(status_snapshot(&status, primary_pull_request(&bound)))
}

/// One `snapshot` event of the contract's status stream.
///
/// Local and remote halves are sent together because they're read together: one
/// `git status --porcelain=2 --branch` carries branch, dirty paths and
/// ahead/behind counts, so splitting them would report a remote half never
/// asked for separately.
fn status_snapshot(status: &GetGitStatusResponse, pr: Option<&BoundPullRequest>) -> Value {
    json!({
        "_tag": "snapshot",
        "local": local_status(status),
        "remote": remote_status(status, pr),
    })
}

/// The same branch state, flattened, as `vcs.refreshStatus` returns it.
///
/// The subscription and this method read one `git status`, so a refresh is the
/// same call the poll makes, not a second notion of the status; the client
/// merges the stream's two halves into exactly this shape anyway.
pub async fn status_result(
    conversations: &dyn ConversationDao,
    workspaces: &dyn WorkspaceListing,
    sandboxes: &dyn SandboxConnector,
    pull_requests: &dyn BoundPullRequestSource,
    viewer: &ScopeContext,
    cwd: &str,
) -> Result<Value, WorkspaceAccessError> {
    let reads = StatusReads {
        conversations,
        workspaces,
        sandboxes,
        pull_requests,
    };
    let (status, bound) = read_status(&reads, viewer, cwd).await?;
    Ok(flat_status(&status, primary_pull_request(&bound)))
}

/// Both halves in one object, which is what the client's own reducer builds out
/// of the stream's `snapshot`.
fn flat_status(status: &GetGitStatusResponse, pr: Option<&BoundPullRequest>) -> Value {
    let mut flat = local_status(status);
    if let (Some(flat), Value::Object(remote)) = (flat.as_object_mut(), remote_status(status, pr)) {
        flat.extend(remote);
    }
    flat
}

/// What [`read_status`] reads from.
struct StatusReads<'a> {
    conversations: &'a dyn ConversationDao,
    workspaces: &'a dyn WorkspaceListing,
    sandboxes: &'a dyn SandboxConnector,
    pull_requests: &'a dyn BoundPullRequestSource,
}

/// The Sandbox's branch state and the pull requests the Task is bound to, read
/// together so a pull request that appears without the checkout changing still
/// makes the snapshot differ and reaches the poll's dedupe.
///
/// For one repository of a multi-repository Task, only the bindings of that
/// repository: another repository's pull request is not this branch's.
async fn read_status(
    reads: &StatusReads<'_>,
    viewer: &ScopeContext,
    cwd: &str,
) -> Result<(GetGitStatusResponse, Vec<BoundPullRequest>), WorkspaceAccessError> {
    let checkout = workspace::addressed_checkout(reads.conversations, viewer, cwd).await?;
    let task_id = checkout.task_id.as_str();
    let client = reads
        .sandboxes
        .sandbox_client(task_id)
        .await
        .map_err(workspace::sandbox_access)?;
    let status = client
        .get_git_status_for_task(Some(task_id), checkout.repository.as_deref())
        .await
        .map_err(|status| {
            workspace::sandbox_access(classify_grpc_error(status, "get_git_status"))
        })?;
    let bound = bound_to_checkout(reads, viewer, &checkout).await?;
    Ok((status, bound))
}

/// The Task's bound pull requests a checkout shows: all of them for the
/// worktree, and for one repository only those whose `owner/repo` is its remote.
async fn bound_to_checkout(
    reads: &StatusReads<'_>,
    viewer: &ScopeContext,
    checkout: &workspace::AddressedCheckout,
) -> Result<Vec<BoundPullRequest>, WorkspaceAccessError> {
    let mut bound = reads
        .pull_requests
        .bound_pull_requests(&checkout.task_id)
        .await;
    if let Some(repository) = checkout.repository.as_deref() {
        let placed = task_folders::placed_checkout(
            reads.conversations,
            reads.workspaces,
            viewer,
            &checkout.task_id,
            repository,
        )
        .await?;
        bound.retain(|pr| {
            placed
                .as_ref()
                .is_some_and(|placed| task_folders::remote_is(&placed.remote_url, &pr.repository))
        });
    }
    Ok(bound)
}

/// The half of the status one `git status --porcelain=2 --branch` reads about
/// the checkout itself.
fn local_status(status: &GetGitStatusResponse) -> Value {
    let insertions: u32 = status
        .working_tree_files
        .iter()
        .map(|file| file.insertions)
        .sum();
    let deletions: u32 = status
        .working_tree_files
        .iter()
        .map(|file| file.deletions)
        .sum();
    json!({
        "isRepo": status.is_repo,
        "hasPrimaryRemote": status.has_primary_remote,
        "isDefaultRef": status.is_default_ref,
        "refName": if status.ref_name.is_empty() {
            Value::Null
        } else {
            json!(status.ref_name)
        },
        "hasWorkingTreeChanges": status.has_working_tree_changes,
        "workingTree": {
            "files": status
                .working_tree_files
                .iter()
                .map(|file| json!({
                    "path": file.path,
                    "insertions": file.insertions,
                    "deletions": file.deletions,
                }))
                .collect::<Vec<Value>>(),
            "insertions": insertions,
            "deletions": deletions,
        },
    })
}

/// The half about where the checkout stands against its upstream. Read from the
/// same command, so it is never reported without the local half beside it.
fn remote_status(status: &GetGitStatusResponse, pr: Option<&BoundPullRequest>) -> Value {
    json!({
        "hasUpstream": status.has_upstream,
        "aheadCount": status.ahead_count,
        "behindCount": status.behind_count,
        // Measured against the default branch, so Create PR stays enabled after
        // a push zeroes `aheadCount`.
        "aheadOfDefaultCount": status.ahead_of_default_count,
        // The pull request the Task is bound to, joined in from the Binding one
        // level up; `null` when it has none.
        "pr": pr.map_or(Value::Null, pull_request_json),
    })
}

/// One bound pull request, in the shape T3's `VcsStatusChangeRequest` wants.
fn pull_request_json(pr: &BoundPullRequest) -> Value {
    json!({
        "number": pr.number,
        "title": pr.title,
        "url": pr.url,
        "baseRef": pr.base_ref,
        "headRef": pr.head_ref,
        "state": t3_pr_state(&pr.state_kind),
        "isDraft": is_draft(&pr.state_kind),
    })
}

/// Why a linked pull request could not be summarized.
pub enum PullRequestSummaryError {
    /// No active binding names this reference, none the viewer may read, or no
    /// readable Task's binding resolved (a refresh that couldn't reach GitHub).
    /// One answer for all three: telling them apart would disclose a Task
    /// exists.
    Unknown,
    Store(sqlx::Error),
}

/// The live fields of one linked pull request, as T3's `PullRequestSummary`.
///
/// Read from the readable Task's binding, not GitHub — a database read, except
/// a still-NULL binding costs one GitHub call to fill, once. Answers only for a
/// pull request some Task is bound to; an arbitrary reference is
/// `pullRequests.detail`'s job.
pub(crate) async fn pull_request_summary(
    conversations: &dyn ConversationDao,
    pull_requests: &dyn BoundPullRequestSource,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
) -> Result<Value, PullRequestSummaryError> {
    let (_, pr) = readable_binding(conversations, pull_requests, viewer, target)
        .await?
        .ok_or(PullRequestSummaryError::Unknown)?;
    Ok(pull_request_summary_json(
        target.project_id,
        target.repository,
        &pr,
    ))
}

/// A Task the viewer may read that is bound to `target`'s pull request, and
/// that binding. Reading a linked pull request is authorized through it.
pub(crate) async fn readable_binding(
    conversations: &dyn ConversationDao,
    pull_requests: &dyn BoundPullRequestSource,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
) -> Result<Option<(Conversation, BoundPullRequest)>, PullRequestSummaryError> {
    let (repository, number) = (target.repository, target.number);
    let Some(bound) = pull_requests
        .tasks_bound_to(target.host.map(str::to_string), repository, number)
        .await
    else {
        return Ok(None);
    };
    let readable = conversations
        .readable_by_ids(viewer, &bound.task_ids)
        .await
        .map_err(PullRequestSummaryError::Store)?;
    // Resolve only from a readable Task's binding: `bound_pull_requests`
    // refreshes an unfetched binding on the creator's token, so authorizing
    // first is what keeps a viewer from spending it on Tasks they cannot read.
    // Every binding on one reference recovers the same pull request, so the
    // first readable Task that still carries it answers for all of them.
    for conversation in readable {
        if let Some(pr) = pull_requests
            .bound_pull_requests(&conversation.task_id)
            .await
            .into_iter()
            .find(|pr| {
                pr.number == number
                    && pr.host.eq_ignore_ascii_case(bound.repo.host())
                    && pr.repository.eq_ignore_ascii_case(repository)
            })
        {
            return Ok(Some((conversation, pr)));
        }
    }
    Ok(None)
}

fn pull_request_summary_json(project_id: &str, repository: &str, pr: &BoundPullRequest) -> Value {
    let mut summary = json!({
        "provider": pr.provider.as_str(),
        "projectId": project_id,
        // The reference the caller asked with, so the answer keys against the
        // request even where the binding recorded a different capitalization.
        "repository": repository,
        "number": pr.number,
        "title": pr.title,
        "url": pr.url,
        "state": t3_pr_state(&pr.state_kind),
        "isDraft": is_draft(&pr.state_kind),
        "headBranch": pr.head_ref,
        "baseBranch": pr.base_ref,
        "updatedAt": pr.status_read_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    if let Some(entry) = &pr.merge_queue {
        summary["mergeQueue"] = merge_queue_json(entry);
    }
    summary
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
#[path = "review_tests.rs"]
pub(crate) mod tests;
