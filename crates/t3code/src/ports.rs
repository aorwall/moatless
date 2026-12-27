//! What this module needs from the rest of the backend in order to write.
//!
//! Everything else here is a database read, so the module's other dependencies
//! are DAOs. `SandboxConnector` is the same kind of narrow port for the one
//! write that is not a query.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moatless_api_schemas::agent::AgentDescriptor;
use moatless_tasks::task::group::{GroupExpectation, TaskGroup};
use moatless_types::access_control::ScopeContext;
use moatless_types::issue_tracker::{
    CreatedIssue, IssueAssigneeCandidate, IssueCandidates, IssueCommentPage, IssueDetail,
    IssueDraft, IssueEdit, IssueListQuery, IssuePage, IssueTrackerError, IssueTrackerWorkspace,
};
use moatless_types::pull_request_conversation::{
    Candidates, FileContentsPair, MergeQueueEntry, PullRequestActivity, PullRequestArtifactPage,
    PullRequestFileStat, PullRequestLabelCandidate, PullRequestReviewerCandidate,
    PullRequestStatus, PullRequestWrite, ReviewThreadCommentPage,
};
use moatless_types::source_control::{Definition, SourceControlProviderKind, SourceControlRepo};
use moatless_types::store::StoreError;
use moatless_types::task::{TaskRelationType, Visibility};
use moatless_workspace_types::schemas::repository::BranchListResponse;
use uuid::Uuid;

use moatless_types::agent::{AgentMode, Harness};

/// The Workspace Scripts a Task runs against, read through the Task.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait WorkspaceScriptSource: Send + Sync {
    /// `None` when the viewer cannot read the Task, it does not exist, or its
    /// Workspace is gone: the same answer as everywhere else a scoped read
    /// finds nothing. `Some(vec)`, maybe empty, when it is readable.
    async fn scripts_for_task(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<Option<Vec<moatless_workspace_types::workspace::ScriptConfig>>, StoreError>;
}

/// Why a command was not carried out — an *anticipated* outcome the client can
/// render as a typed failure. A defect means a bug in this server, not this.
#[derive(Debug, Clone)]
pub enum CommandRefusal {
    /// The command exists in T3's contract and this surface does not implement
    /// it.
    Unsupported { command: String, reason: String },
    /// The Task is gone, closed, or not one this viewer may write to. The three
    /// are deliberately not distinguished: telling somebody a Task they cannot
    /// read exists is itself a disclosure.
    NotWritable { task_id: String },
    /// The request was understood and is wrong — a model we never published, a
    /// provider the Thread cannot run, a Workspace with no repository.
    Rejected { message: String },
    /// The write was attempted and failed. The cause is logged, not sent.
    Failed { message: String },
}

impl CommandRefusal {
    pub fn message(&self) -> String {
        match self {
            Self::Unsupported { command, reason } => {
                format!("`{command}` is not supported by this server. {reason}")
            }
            Self::NotWritable { task_id } => {
                format!("Thread {task_id} cannot be written to from here.")
            }
            Self::Rejected { message } | Self::Failed { message } => message.clone(),
        }
    }
}

/// One attachment the client sent with a turn, in either form the contract
/// allows.
///
/// Which form arrives is decided by the `attachmentUploads` capability
/// [`descriptor`](crate::rpc::config::descriptor) reports; both keep working as
/// a union, not a replacement.
pub enum TurnAttachment {
    /// Bytes sent inline in the command. [`commands`](super::commands) has
    /// already validated the payload; `mime_type` and the byte length are what
    /// the bytes actually are, not what the client declared.
    Inline {
        /// The name the person's file had, for the transcript and the download.
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    /// An upload that already exists, named by the id
    /// `attachments.createUploadUrl` minted for it. Carries no bytes.
    ///
    /// An id proves nothing alone; `kind` is checked against the stored row —
    /// see [`AttachmentKind::accepts`].
    Uploaded {
        attachment_id: String,
        kind: AttachmentKind,
    },
}

/// Which member of the attachment union a turn claims an upload under.
///
/// The two differ in what they accept, so the claim decides which limits the
/// stored file must satisfy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    File,
}

impl AttachmentKind {
    /// Whether a stored upload could have been minted under this member.
    ///
    /// An id alone is not provenance: a file stored via Moatless's own
    /// multipart route could otherwise be claimed past what
    /// `attachments.createUploadUrl` would have signed for.
    #[must_use]
    pub fn accepts(self, mime_type: &str, size_bytes: i64) -> bool {
        let mime_type = mime_type.trim().to_ascii_lowercase();
        match self {
            Self::Image => {
                crate::attachments::SUPPORTED_IMAGE_MIME_TYPES.contains(&mime_type.as_str())
                    && (1..=crate::attachments::MAX_IMAGE_BYTES).contains(&size_bytes)
            }
            Self::File => (1..=crate::attachments::MAX_FILE_BYTES).contains(&size_bytes),
        }
    }
}

/// One turn, as this surface understood it.
pub struct ThreadTurn {
    pub task_id: String,
    pub text: String,
    /// The id the client minted. Persisted verbatim so the client can retire
    /// its optimistic copy.
    pub message_uuid: String,
    /// A catalog model id, already translated out of T3's published slug.
    pub model: Option<String>,
    /// Another harness than the Task's, switched to before the turn is sent.
    pub harness: Option<Harness>,
    pub agent_mode: Option<AgentMode>,
    /// The reasoning effort selected for this turn, in the agent's own
    /// vocabulary. `None` leaves the agent on its own default.
    pub effort: Option<String>,
    /// The images that came with the turn, in the order the composer held them.
    /// Empty for the overwhelming majority of turns.
    pub attachments: Vec<TurnAttachment>,
    /// The skills to activate for this turn, in the order the person picked
    /// them. Read out of the `$name` mentions the composer leaves in
    /// [`Self::text`] — `skills::activated`.
    pub skills: Vec<String>,
    /// Hold the turn until the active one ends rather than steering into it:
    /// the command's `dispatchMode: "queue"`.
    pub queue: bool,
    /// Start a new agent session for this turn: T3's `freshContext`, which
    /// `/clear` arms. Earlier Messages stay in the transcript.
    pub start_fresh: bool,
    /// Stop the active turn first, so this one runs next: T3's "Stop and send".
    /// One step with the send, which stops nothing when it is refused or
    /// replayed.
    pub restart: Option<RestartTurn>,
    /// The JSON Schema of the result this turn is asked to submit: T3's
    /// `outputSchema`.
    pub output_schema: Option<serde_json::Value>,
}

/// What a [`ThreadTurn::restart`] stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartTurn {
    /// The Turn the person saw running, as in [`ThreadCommandSink::interrupt`].
    pub turn_number: Option<i32>,
}

/// A new Thread, as this surface understood it.
pub struct NewThread {
    /// The id the client minted and has already navigated to.
    pub task_id: String,
    /// The T3 Project, which is a Moatless Workspace.
    pub workspace_id: String,
    /// The provider instance the person picked, which decides which agent runs
    /// the thread. The transport within that kind is not selectable from T3.
    pub instance: String,
    /// A catalog model id.
    pub model: Option<String>,
    /// The branch the person picked, if any. `None` falls back to the primary
    /// repository's default branch when the Task is created.
    pub branch: Option<String>,
    /// The first message, when the command carried one.
    pub first_message: Option<ThreadTurn>,
    /// Whether to start the Sandbox for a Task created with no first message (a
    /// create carrying one always provisions) — for wanting the Sandbox for
    /// something other than an agent turn, such as running a Script from a
    /// draft.
    pub provision: bool,
    /// The runtime mode the person picked, when the agent supports it.
    pub runtime_mode: Option<moatless_types::agent::RuntimeMode>,
}

/// A title and model change, as this surface understood it.
pub struct ThreadMeta {
    pub task_id: String,
    /// A rename. Absent for the client's auto-title, which this surface drops.
    pub title: Option<String>,
    /// A catalog model id of `harness`, or of the Task's own harness.
    pub model: Option<String>,
    /// Another harness than the Task's, to switch to.
    pub harness: Option<Harness>,
}

/// The pull request a link or an unlink command named, as this surface
/// understood it.
///
/// `source` and `url` are not carried: Moatless derives both from the path that
/// wrote the Binding and from host/repository/number.
pub struct ThreadPullRequestRef {
    pub task_id: String,
    /// The git host T3 keys the link by. Only `github.com` can be bound.
    pub host: String,
    /// `owner/name`.
    pub repository: String,
    pub number: i64,
}

/// The Linear issue a link or an unlink command named. `url`, `title` and
/// `source` are not carried: the link reads them from Linear.
pub struct ThreadIssueRef {
    pub task_id: String,
    /// A Linear team key.
    pub scope: String,
    /// A Linear identifier, `SP-12`.
    pub key: String,
}

/// A fork, as this surface understood it.
pub struct ForkThread {
    pub side_chat: bool,
    pub title: Option<String>,
    /// The id the client minted for the fork and has already navigated to — the
    /// same convention [`NewThread::task_id`] follows.
    pub new_task_id: String,
    pub source_task_id: String,
    /// The source Task's turn the copy stops after. `None` cuts after its
    /// newest turn that reached a terminal status.
    pub at_turn: Option<i32>,
    /// The fork's own first message. `None` creates it idle.
    pub message: Option<String>,
    /// Join the source Task's Sandbox on its shared checkout instead of
    /// provisioning one from a copy of its workspace archive.
    pub same_sandbox: bool,
    /// A catalog model id, already translated out of T3's published slug.
    pub model: Option<String>,
    /// Another harness than the source's, which the fork runs.
    pub harness: Option<Harness>,
    pub agent_mode: Option<AgentMode>,
    /// The reasoning effort for the first turn, in the agent's own vocabulary.
    /// `None` leaves the agent on its own default.
    pub effort: Option<String>,
}

/// An answer to a question the agent asked.
pub struct QuestionAnswer {
    pub task_id: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub payload: Option<serde_json::Value>,
}

/// One change to the turns a thread has queued, each named by its message id.
pub enum QueueChange {
    Cancel {
        message_uuid: String,
    },
    /// `attachments` replaces the message's files when `Some`.
    Edit {
        message_uuid: String,
        text: String,
        attachments: Option<Vec<TurnAttachment>>,
    },
    /// Move before `before`, or to the end of the queue.
    Reorder {
        message_uuid: String,
        before: Option<String>,
    },
    /// Deliver what a stop left waiting.
    Resume,
    /// Deliver what a stop left waiting, this message first.
    Start {
        message_uuid: String,
    },
}

/// The agent catalog, as this viewer can use it.
#[async_trait]
pub trait AgentCatalogSource: Send + Sync {
    async fn list(&self, viewer: &ScopeContext) -> Vec<AgentDescriptor>;
}

/// One Task that names another as its parent.
///
/// Carries no access decision: whether the child may be shown is settled by
/// re-reading it through
/// [`ConversationDao::readable_by_ids`](crate::dao::ConversationDao::readable_by_ids).
pub struct ChildTask {
    pub task_id: String,
    /// Whether this fork is a side chat excluded from child-task listings.
    pub side_chat: bool,
    /// Which parent edge this is. Both make the child a child; they differ in
    /// what a reader should call it.
    pub relation: TaskRelationType,
}

/// The Tasks that name a Task as their parent.
///
/// A port, not a query: relations are the Task band's vocabulary. Access is not
/// this port's business — it answers with every edge and the caller narrows to
/// what the viewer may read.
#[async_trait]
pub trait TaskRelationSource: Send + Sync {
    async fn children(&self, parent_task_id: &str) -> Result<Vec<ChildTask>, StoreError>;

    /// The edge naming the Task `child_task_id` was spawned by or forked from;
    /// `None` for a Task with neither.
    async fn parent(&self, child_task_id: &str) -> Result<Option<ParentTask>, StoreError>;
}

/// One Task's parent edge, as [`TaskRelationSource::parent`] answers it.
pub struct ParentTask {
    pub side_chat: bool,
    pub task_id: String,
    pub relation: TaskRelationType,
    /// The source turn a fork was cut after, from the edge's context. `None`
    /// for a fork of the whole thread, and for every other relation.
    pub at_turn: Option<i32>,
}

/// One skill a Workspace's agent would load, as the composer's `/` menu needs
/// it.
pub struct WorkspaceSkill {
    pub name: String,
    pub description: String,
    /// The plugin that ships it, for a skill that comes from one. `None` means
    /// the Workspace repository's own tree.
    pub plugin_name: Option<String>,
}

/// One command a harness reported its session offers, as `/name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessSlashCommand {
    pub name: String,
    /// Empty when the harness gives none.
    pub description: String,
    /// Empty for a command that takes nothing after its name.
    pub argument_hint: String,
}

/// The skills a Workspace's agent would load, in the order they are offered.
///
/// A port because it reaches a git host: `.claude/skills` is fetched live, and
/// the plugin half resolves this viewer's own skill set — the list is
/// per-viewer, not per-workspace.
#[async_trait]
pub trait SkillCatalog: Send + Sync {
    /// `caller` and `viewer` name the same person; both are needed because
    /// [`ScopeContext::user_id`] is not always a `Uuid`.
    ///
    /// Returns an empty list, not an error, for an unreadable/repository-less
    /// Workspace or any git-host failure — the cause is logged where it
    /// happens.
    async fn list_for_workspace(
        &self,
        viewer: &ScopeContext,
        caller: Uuid,
        workspace_id: &str,
    ) -> Vec<WorkspaceSkill>;

    /// Per harness, the commands `task_id`'s session reported, else those the
    /// newest session of `viewer`'s in `workspace_id` reported. A harness
    /// with no report is absent; a failed read is logged and lists nothing.
    async fn slash_commands(
        &self,
        viewer: &ScopeContext,
        workspace_id: &str,
        task_id: Option<&str>,
    ) -> Vec<(Harness, Vec<HarnessSlashCommand>)>;
}

/// Why a repository's branches could not be listed.
///
/// [`Self::None`] answers the picker with an empty list; the other two are
/// surfaced or logged where the frame is built.
#[derive(Debug)]
pub enum BranchListError {
    /// Nothing to list: the repository is gone, or it is not one this viewer
    /// can be shown. Indistinguishable on purpose, so a guessed id discloses
    /// nothing.
    None,
    /// The repository is there and its branches could not be fetched — no token
    /// connected, or the git host refused. Surfaced in the picker verbatim,
    /// which is where the "connect your account" prompt has to land.
    Unavailable(String),
    /// This deployment failed to answer. The cause is logged, not sent.
    Failed(moatless_types::store::StoreError),
}

/// A repository's branches, read from its git host.
///
/// The one read here that isn't a database query — needed before any Sandbox
/// exists.
#[async_trait]
pub trait RepositoryBranchSource: Send + Sync {
    async fn list_branches(
        &self,
        viewer: &ScopeContext,
        repository_id: &str,
    ) -> Result<BranchListResponse, BranchListError>;
}

/// The pull request a Task is bound to, in the shape the status surface
/// reports.
///
/// Base and head are non-optional: a binding predating them yields no
/// `BoundPullRequest` at all, rather than one with blank branches.
#[derive(Clone)]
pub struct BoundPullRequest {
    pub provider: SourceControlProviderKind,
    /// Lower case, with a non-default port.
    pub host: String,
    pub number: u64,
    /// The binding's repository, as `owner/repo`.
    pub repository: String,
    pub title: String,
    pub url: String,
    pub base_ref: String,
    pub head_ref: String,
    /// The binding's normalized state kind: `open`, `draft`, `merged` or
    /// `closed`. The status surface collapses `draft` to `open` for T3's
    /// three-value set.
    pub state_kind: String,
    /// Its place in the base branch's merge queue, as last read.
    pub merge_queue: Option<MergeQueueEntry>,
    /// When this deployment last read the pull request's state from its host —
    /// not when the host last changed it, which no binding records. The client
    /// orders observations of one pull request by it, advancing only when the
    /// status does.
    pub status_read_at: DateTime<Utc>,
}

/// The one of a Task's bound pull requests the singular surfaces report.
///
/// A live pull request outranks a settled one, and the newest number breaks the
/// tie — ordering on the number, not a timestamp, keeps every reader's answer
/// the same.
pub fn primary_pull_request(bound: &[BoundPullRequest]) -> Option<&BoundPullRequest> {
    bound
        .iter()
        .max_by_key(|pr| (is_live_pull_request(&pr.state_kind), pr.number))
}

/// Whether a binding's state kind is one a person can still act on.
fn is_live_pull_request(state_kind: &str) -> bool {
    !matches!(state_kind, "merged" | "closed")
}

/// A binding's state kind, mapped onto T3's three-value set. A draft reports as
/// `open`, because neither `VcsStatusChangeRequestState` nor `PullRequestState`
/// has a `draft`; [`is_draft`] carries the distinction beside the state.
pub(crate) fn t3_pr_state(state_kind: &str) -> &'static str {
    match state_kind {
        "merged" => "merged",
        "closed" => "closed",
        _ => "open",
    }
}

/// Whether a binding's state kind is `draft`, for T3's `isDraft`. Reported
/// beside every state, so a client that keeps a summary does not have to tell a
/// server that omits the field from one saying the pull request left draft.
pub(crate) fn is_draft(state_kind: &str) -> bool {
    state_kind == "draft"
}

/// A pull request resolved from a reference, in the shape T3's
/// `GitResolvedPullRequest` reports: base and head are the branch names, and
/// `state` is one of `open`, `closed` or `merged`.
pub struct ResolvedPullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub base_branch: String,
    pub head_branch: String,
    pub state: String,
}

/// The Tasks bound to one pull request, and the repository it is in.
#[derive(Clone, Debug)]
pub struct BoundTasks {
    pub repo: SourceControlRepo,
    pub task_ids: Vec<String>,
}

/// Why a pull-request reference could not be resolved.
///
/// [`Self::NotFound`] and [`Self::Unavailable`] are surfaced to the dialog
/// verbatim; [`Self::Failed`] is this deployment's own failure, logged rather
/// than sent.
#[derive(Debug)]
pub enum PullRequestError {
    NotFound,
    Unavailable(String),
    Failed(String),
}

/// The pull request a Task is bound to, and resolution of references against a
/// repository's git host.
///
/// A port, not a DAO: resolving a reference reaches the git host, and
/// `crates/t3code` stays free of any GitHub knowledge.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait BoundPullRequestSource: Send + Sync {
    /// Every pull request `task_id` is bound to. Access is checked before this
    /// is called, so it takes no viewer.
    ///
    /// May be several, in no significant order; callers reporting one pick it
    /// with [`primary_pull_request`].
    async fn bound_pull_requests(&self, task_id: &str) -> Vec<BoundPullRequest>;

    /// The Tasks bound to `repository#number` on `host` (GitHub's when
    /// `None`), oldest binding first; `None` when there are none.
    ///
    /// Must not resolve or refresh a binding: the viewer is not yet authorized
    /// against these Tasks.
    async fn tasks_bound_to(
        &self,
        host: Option<String>,
        repository: &str,
        number: u64,
    ) -> Option<BoundTasks>;

    /// Resolve a pull-request reference against a repository, for the attach-PR
    /// dialog. `reference` is already trimmed and is a bare number or
    /// `owner/repo#N`.
    async fn resolve_pull_request(
        &self,
        viewer: &ScopeContext,
        repository_id: &str,
        reference: &str,
    ) -> Result<ResolvedPullRequest, PullRequestError>;

    /// The open pull request whose head branch is `head`, if any — the signal a
    /// Task created on a PR's head branch is bound to it. `None` on any
    /// failure, so an unreachable host creates it unbound rather than refused.
    async fn open_pull_request_for_head(
        &self,
        viewer: &ScopeContext,
        repository_id: &str,
        head: &str,
    ) -> Option<ResolvedPullRequest>;
}

pub use moatless_types::pull_request_conversation::{
    ChangedFile, PullRequestListItem, PullRequestListPage, PullRequestListQuery,
    PullRequestOverview, PullRequestPatchPage,
};

/// Pull requests read from, and written to, their git host's driver.
///
/// Every call is made with the viewer's own credential for the repository's
/// host, never a Workspace's or an App's: one who has none is refused with
/// [`PullRequestError::Unavailable`] saying so. The caller has already
/// checked the viewer may reach the pull request.
#[async_trait]
pub trait PullRequestReviewSource: Send + Sync {
    /// Each repository `workspace_id` places whose host serves the pull
    /// request page, primary first. Empty when the viewer cannot read the
    /// Workspace or it places none such.
    async fn project_repositories(
        &self,
        viewer: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<SourceControlRepo>, PullRequestError>;

    /// Each such repository a Task in `workspace_id` works in, over the Tasks
    /// `viewer` may read.
    async fn task_repositories(
        &self,
        viewer: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<SourceControlRepo>, PullRequestError>;

    /// What `repo`'s host can do, narrowed to the version it runs.
    async fn definition(&self, repo: &SourceControlRepo) -> Result<Definition, PullRequestError>;

    /// The viewer's login on `repo`'s host; `None` when they have no
    /// credential for it.
    async fn viewer_login(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
    ) -> Result<Option<String>, PullRequestError>;

    /// `PullRequestReviews::expire_reads` on `repo`'s host.
    async fn expire_reads(
        &self,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<(), PullRequestError>;

    /// `PullRequestReviews::list`, as `viewer`.
    async fn list(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        query: &PullRequestListQuery,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<PullRequestListPage, PullRequestError>;

    async fn overview(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<PullRequestOverview, PullRequestError>;

    /// `PullRequestReviews::patch_page`, as `viewer`.
    async fn patch_page(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
    ) -> Result<PullRequestPatchPage, PullRequestError>;

    /// `PullRequestReviews::commit_patch_page`, as `viewer`.
    async fn commit_patch_page(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        sha: &str,
        page: u32,
    ) -> Result<PullRequestPatchPage, PullRequestError>;

    /// `PullRequestReviews::activity`, as `viewer`.
    async fn activity(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<PullRequestActivity, PullRequestError>;

    /// `PullRequestReviews::thread_comments`, as `viewer`.
    async fn thread_comments(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        thread_id: &str,
        cursor: Option<&str>,
    ) -> Result<ReviewThreadCommentPage, PullRequestError>;

    /// The pull request's labels, requested reviewers and head commit checks.
    async fn status(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<PullRequestStatus, PullRequestError>;

    /// Make `write` to the pull request as `viewer`.
    async fn write(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        write: &PullRequestWrite,
    ) -> Result<(), PullRequestError>;

    /// `PullRequestReviews::label_candidates`, as `viewer`.
    async fn label_candidates(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<Candidates<PullRequestLabelCandidate>, PullRequestError>;

    /// The people who could review the pull request matching `query`.
    async fn reviewer_candidates(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        query: Option<&str>,
    ) -> Result<Candidates<PullRequestReviewerCandidate>, PullRequestError>;

    /// `PullRequestReviews::file_stats`, as `viewer`.
    async fn file_stats(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<Option<Vec<PullRequestFileStat>>, PullRequestError>;

    /// `PullRequestReviews::file_contents`, as `viewer`.
    async fn file_contents(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        file: &ChangedFile<'_>,
    ) -> Result<FileContentsPair, PullRequestError>;

    /// `PullRequestReviews::artifacts`, as `viewer`.
    async fn artifacts(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
        head_sha: Option<&str>,
    ) -> Result<PullRequestArtifactPage, PullRequestError>;
}

/// The viewer's connected GitHub identity, for the Source Control panel's auth
/// badge. `account` is the GitHub login the credential recorded, when known.
pub struct GithubIdentity {
    pub account: Option<String>,
}

/// Whether the viewer has a usable GitHub credential, read from their own
/// provider-token row rather than from how this session authenticated.
///
/// A port because `crates/t3code` stays free of credential storage: which rows
/// count and how a stale one is told apart live on the backend side of this
/// boundary.
#[async_trait]
pub trait SourceControlAuthSource: Send + Sync {
    /// The viewer's connected GitHub identity, or `None` when they have no
    /// usable GitHub credential.
    async fn github_identity(&self, viewer: &ScopeContext) -> Option<GithubIdentity>;
}

/// What `attachments.createUploadUrl` was told the file is, carried through the
/// minted URL and re-stated here when the bytes arrive.
///
/// Not what the client said on the upload request itself — these are the values
/// this server validated at mint time and signed into the URL.
pub struct DeclaredAttachment {
    pub filename: String,
    pub mime_type: String,
}

/// Why an attachment's bytes could not be stored or removed.
#[derive(Debug)]
pub enum AttachmentStoreError {
    /// Not this viewer's attachment. Only reachable on delete: the upload route
    /// stores under an id this server minted for the viewer holding the URL.
    Forbidden,
    /// The deployment failed to carry it out. The cause is logged, not sent.
    Failed(String),
}

/// Where a chat attachment's bytes live.
///
/// The id is minted before the bytes move — [`attachments`](crate::attachments)
/// hands the client a URL naming it — so this is `store` under a chosen id, not
/// a create that returns one; S3 and the metadata table stay behind this
/// boundary.
#[async_trait]
pub trait AttachmentStore: Send + Sync {
    /// Store `bytes` under `attachment_id`. The length has already been checked
    /// against what the mint declared.
    async fn store(
        &self,
        viewer: &ScopeContext,
        attachment_id: &str,
        declared: DeclaredAttachment,
        bytes: Vec<u8>,
    ) -> Result<(), AttachmentStoreError>;

    /// Remove an attachment's bytes and its metadata. An id that names nothing
    /// is not a failure: the composer deletes an attachment it abandoned
    /// without knowing whether the upload ever landed.
    async fn delete(
        &self,
        viewer: &ScopeContext,
        attachment_id: &str,
    ) -> Result<(), AttachmentStoreError>;
}

/// Why an Artifact's visibility could not be set.
#[derive(Debug)]
pub enum ArtifactVisibilityError {
    /// No published Artifact by that id on a Task this viewer can read. One
    /// answer for both, so a caller cannot probe for another tenant's pages.
    NotFound,
    /// The viewer can read the Task but not change it.
    Forbidden,
    /// The deployment failed to carry it out. The cause is logged, not sent.
    Failed(String),
}

/// Who may read an Artifact a Task published. A port because Artifacts and
/// the write check on them are the Task band's.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ArtifactVisibilitySetter: Send + Sync {
    async fn set_visibility(
        &self,
        viewer: &ScopeContext,
        artifact_id: &str,
        visibility: Visibility,
    ) -> Result<(), ArtifactVisibilityError>;
}

/// Why a secret request could not be answered.
#[derive(Debug)]
pub enum SecretRequestAnswerError {
    /// No such request on a Task this viewer can read.
    NotFound,
    AlreadyAnswered,
    /// The Task already holds a secret under the pasted key's name.
    KeyTaken,
    /// The viewer may not answer it, or sent an answer it cannot take; the
    /// message says which, for the card to show.
    Refused(String),
    /// The deployment failed to store it. The cause is logged, not sent.
    Failed(String),
}

/// Saves what a person gives a Task's agent: the answer to a request it made,
/// or a key pasted in the composer. A port because the request, the secret
/// store and the wake are the Task band's.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait SecretRequestAnswerer: Send + Sync {
    async fn answer(
        &self,
        viewer: &ScopeContext,
        login: &str,
        task_id: &str,
        activity_id: uuid::Uuid,
        answer: moatless_tasks::secret_request::service::Answer,
    ) -> Result<(), SecretRequestAnswerError>;

    async fn save_pasted(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        pasted: moatless_tasks::secret_request::service::PastedSecret,
    ) -> Result<(), SecretRequestAnswerError>;
}

/// The Scripts a settle acts on, between the settle and the Sandbox's release.
#[async_trait]
pub trait SettleScripts: Send + Sync {
    /// End the Task's running `stop_on_settle` Scripts and, unless
    /// `shares_sandbox`, start its `run_on_settle` ones. Returns the terminals
    /// it started, for [`Self::wait_settled`]. Never starts a Sandbox.
    async fn on_settle(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        shares_sandbox: bool,
    ) -> Vec<String>;

    /// Return once every terminal in `started` has exited, or a bounded wait
    /// has passed: a cleanup that hangs must not keep the Sandbox up for good.
    async fn wait_settled(&self, task_id: &str, started: &[String]);
}

/// A [`SettleScripts`] that has nothing to run or stop.
#[cfg(test)]
pub(crate) struct NoSettleScripts;

#[cfg(test)]
#[async_trait]
impl SettleScripts for NoSettleScripts {
    async fn on_settle(&self, _: &ScopeContext, _: &str, _: bool) -> Vec<String> {
        Vec::new()
    }

    async fn wait_settled(&self, _: &str, _: &[String]) {}
}

/// Everything a T3 command can ask Moatless to do.
#[async_trait]
pub trait ThreadCommandSink: Send + Sync {
    async fn send_turn(
        &self,
        viewer: &ScopeContext,
        turn: ThreadTurn,
    ) -> Result<(), CommandRefusal>;

    async fn create_thread(
        &self,
        viewer: &ScopeContext,
        thread: NewThread,
    ) -> Result<(), CommandRefusal>;

    /// Branch a new Thread off an existing one at one of its completed turns.
    /// Reported the same way `create_thread` is: the client already minted and
    /// navigated to `fork.new_task_id`, so there is nothing to hand back.
    async fn fork(&self, viewer: &ScopeContext, fork: ForkThread) -> Result<(), CommandRefusal>;

    /// Queue a fork's conversation for its parent's next message.
    async fn merge_back(
        &self,
        viewer: &ScopeContext,
        source: &str,
        target: &str,
        through_turn: i32,
    ) -> Result<(), CommandRefusal>;

    /// Drop every turn of this Thread above `keep_through` (`0` empties it) —
    /// the same cut [`fork`](Self::fork) resolves, applied in place.
    ///
    /// Only the conversation moves; the Sandbox's working copy is left as the
    /// deleted turns wrote it — this serves `thread.conversation.revert`, not
    /// `thread.checkpoint.revert`.
    async fn revert(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        keep_through: i32,
    ) -> Result<(), CommandRefusal>;

    async fn update_meta(
        &self,
        viewer: &ScopeContext,
        meta: ThreadMeta,
    ) -> Result<(), CommandRefusal>;

    /// Rename the Task from its conversation with the completion model.
    /// `Ok(false)` when no completion model is configured, which leaves the
    /// renaming to the agent.
    async fn regenerate_title(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<bool, CommandRefusal>;

    /// Stop the turn in flight, leaving the session up: the Sandbox keeps
    /// running, so the next turn starts in the same working copy.
    ///
    /// `turn_number` is the Turn the person saw running; once it has ended this
    /// stops nothing and succeeds. `None` stops whatever is running.
    async fn interrupt(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        turn_number: Option<i32>,
    ) -> Result<(), CommandRefusal>;

    /// Stop the session, which in Moatless is stopping the Sandbox. Compute is
    /// released and the working copy is left for the next start; the client
    /// sends this to release a thread, never to end a turn.
    async fn stop(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// End an agent that ignored [`Self::interrupt`], as
    /// [`force_stop_agent`](moatless_tasks::task::stop::force_stop_agent)
    /// describes. `turn_number` is the Turn the viewer saw ignore it.
    async fn force_stop(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        turn_number: Option<i32>,
    ) -> Result<moatless_tasks::task::stop::ForceStop, CommandRefusal>;

    /// Set how long this thread's Sandbox may sit idle before Moatless stops
    /// it. `0` disables the idle stop; the value lives on the Task, which is
    /// why it travels here rather than through a sandbox port.
    async fn set_idle_timeout(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        minutes: i32,
    ) -> Result<(), CommandRefusal>;

    /// Set which tool calls wait for a person, from this thread's next turn.
    /// The caller has checked the Task's agent supports `mode`.
    async fn set_runtime_mode(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        mode: moatless_types::agent::RuntimeMode,
    ) -> Result<(), CommandRefusal>;

    /// Set who may reach this thread. `Public` grants every signed-in viewer
    /// read *and* write (see
    /// [`moatless_types::access_control::ScopeContext::can_write`]);
    /// `Private` returns it to its scope and owner's own grants. Refuses
    /// `NotWritable` for anyone but the owner or an admin.
    async fn set_visibility(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        visibility: Visibility,
    ) -> Result<(), CommandRefusal>;

    /// Archive a thread, which in Moatless is closing the Task: the row leaves
    /// the sidebar, the Sandbox is removed, and inbound comments stop waking
    /// it. Children are left open: cascading to them is a separate
    /// decision for the caller.
    async fn archive(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Unarchive a thread, which is reopening the Task. No Sandbox is started;
    /// the next message does that.
    async fn unarchive(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Put this thread in the viewer's own listing (following the Task in
    /// Moatless). Any readable Task may be followed; a re-follow writes
    /// nothing. Grants nothing: decides which listing a Task appears in, never
    /// what a viewer may do with it.
    async fn follow(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Take this thread out of the viewer's own listing. Touches that viewer's
    /// follow and nothing else, so it neither ends the Task nor changes what
    /// anyone else sees.
    async fn unfollow(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Settle for the viewer, then release the Sandbox. `scripts` runs in
    /// between: the release waits on the Scripts it started.
    async fn settle(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        scripts: std::sync::Arc<dyn SettleScripts>,
    ) -> Result<(), CommandRefusal>;

    /// Steer a turn sent with `dispatchMode: "queue"` into the active turn. A
    /// turn the agent has already taken is left as it is.
    async fn steer_queued(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        message_uuid: &str,
    ) -> Result<(), CommandRefusal>;

    async fn unsettle(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Change a turn still waiting in the queue, or release a queue a stop
    /// held. A message the agent has already taken is refused, not changed.
    async fn change_queue(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        change: QueueChange,
    ) -> Result<(), CommandRefusal>;

    /// Record that the viewer has seen this thread up to `visited_at`. The
    /// stored mark only moves forward.
    async fn visit(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        visited_at: DateTime<Utc>,
    ) -> Result<(), CommandRefusal>;

    /// Show this thread unread to the viewer again, until their next visit.
    async fn mark_unread(&self, viewer: &ScopeContext, task_id: &str)
    -> Result<(), CommandRefusal>;

    /// Delete the thread and everything it owns. Refuses `NotWritable` for a
    /// viewer who may not delete the Task through the REST API either.
    async fn delete(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        only_if_unused: bool,
    ) -> Result<(), CommandRefusal>;

    async fn snooze(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        snoozed_until: DateTime<Utc>,
    ) -> Result<(), CommandRefusal>;

    async fn unsnooze(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Pin this thread in the viewer's own listing, un-settling it and
    /// clearing its snooze. `order_key` places a fresh pin; a repeated pin
    /// keeps the slot it already has.
    async fn pin(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        order_key: Option<String>,
    ) -> Result<(), CommandRefusal>;

    async fn unpin(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal>;

    /// Let the reaper auto-settle this thread for the viewer again, or opt it
    /// out. Neither settles nor unsettles it.
    async fn set_auto_settle(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        enabled: bool,
    ) -> Result<(), CommandRefusal>;

    /// Move this thread within the viewer's pinned block, to the slot the
    /// client's fractional-index `order_key` names.
    async fn set_pin_order_key(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        order_key: String,
    ) -> Result<(), CommandRefusal>;

    /// Move this thread within the viewer's active block, as
    /// [`ThreadCommandSink::set_pin_order_key`] does in the pinned one.
    async fn set_active_order_key(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        order_key: String,
    ) -> Result<(), CommandRefusal>;

    /// Put this thread in `group`, or take it out of its group with `None`,
    /// in the viewer's own listing. `expected`, when given, is the group the
    /// client saw; a thread in another one is refused. Refused while the
    /// viewer's `threadGroupsEnabled` is off.
    async fn set_group(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        group: Option<TaskGroup>,
        expected: GroupExpectation,
    ) -> Result<(), CommandRefusal>;

    /// Give a question its one answer. Refuses another answer to it, and takes
    /// a repeat of the same one.
    async fn answer_question(
        &self,
        viewer: &ScopeContext,
        answer: QuestionAnswer,
    ) -> Result<(), CommandRefusal>;

    /// Bind a Thread to a pull request, so it appears in `pullRequests` on the
    /// Thread's row. Idempotent: linking one that is already linked reports
    /// success and writes nothing new.
    async fn link_pull_request(
        &self,
        viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal>;

    /// Start or stop a linked pull request's events waking the Thread's agent.
    /// Refuses a pull request the Thread has not linked.
    async fn watch_pull_request(
        &self,
        viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
        watching: bool,
    ) -> Result<(), CommandRefusal>;

    /// Release a Thread's pull request, removing the Binding that joined them
    /// so nothing of the join survives a re-link. Idempotent in the same way
    /// [`ThreadCommandSink::link_pull_request`] is.
    async fn unlink_pull_request(
        &self,
        viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal>;

    /// Bind a Thread to a Linear issue so it appears in `issues` on the
    /// Thread's row, hearing only replies to the Task's own comments there.
    /// Idempotent.
    async fn link_issue(
        &self,
        viewer: &ScopeContext,
        reference: ThreadIssueRef,
    ) -> Result<(), CommandRefusal>;

    /// Release a Thread's Linear issue, deleting the Binding that joined
    /// them. Idempotent.
    async fn unlink_issue(
        &self,
        viewer: &ScopeContext,
        reference: ThreadIssueRef,
    ) -> Result<(), CommandRefusal>;

    /// Approve or decline the task request `request_id` on the Thread
    /// `requester_task_id`. An approval creates the requested Task as the
    /// viewer, so it meets the viewer's own access to its Workspace.
    async fn answer_task_request(
        &self,
        viewer: &ScopeContext,
        requester_task_id: &str,
        request_id: uuid::Uuid,
        approve: bool,
    ) -> Result<(), CommandRefusal>;

    /// Release or withhold the answer `answer_id` held on the Thread
    /// `task_id` for the Task whose request created it.
    async fn release_held_answer(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        answer_id: uuid::Uuid,
        release: moatless_tasks::task_request::service::Release,
    ) -> Result<(), CommandRefusal>;

    /// Approve or decline the Action request `request_id` on the Thread
    /// `requester_task_id`. Only a member of the Action's approver group may,
    /// and only while `shown_hash`, the approval hash of what the card showed,
    /// is the request's own; an approval starts the run.
    async fn answer_action_request(
        &self,
        viewer: &ScopeContext,
        requester_task_id: &str,
        request_id: uuid::Uuid,
        shown_hash: &str,
        approve: bool,
    ) -> Result<(), CommandRefusal>;
}

/// Linear issues, read and written for a person through this deployment's
/// Linear app rather than a credential of theirs.
///
/// Every call names the team (`scope`) it is about; the caller has already
/// checked the person may read a Workspace that declares that team.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait IssueTrackerSource: Send + Sync {
    /// Every Linear workspace this deployment reaches, with its teams.
    async fn workspaces(
        &self,
        viewer: &ScopeContext,
    ) -> Result<Vec<IssueTrackerWorkspace>, IssueTrackerError>;

    /// The Linear user `viewer` is, when Linear knows them.
    async fn viewer(
        &self,
        viewer: &ScopeContext,
        scope: &str,
    ) -> Result<Option<IssueAssigneeCandidate>, IssueTrackerError>;

    /// One page of a team's issues. `viewer_id` is [`Self::viewer`]'s `id`.
    async fn list(
        &self,
        viewer: &ScopeContext,
        query: &IssueListQuery,
        viewer_id: Option<String>,
    ) -> Result<IssuePage, IssueTrackerError>;

    /// A read made for any viewer through the same connection within the last
    /// seconds, unless `refresh` asks Linear itself.
    async fn detail(
        &self,
        viewer: &ScopeContext,
        scope: &str,
        key: &str,
        refresh: bool,
    ) -> Result<IssueDetail, IssueTrackerError>;

    async fn comments(
        &self,
        viewer: &ScopeContext,
        scope: &str,
        key: &str,
        cursor: &str,
    ) -> Result<IssueCommentPage, IssueTrackerError>;

    async fn candidates(
        &self,
        viewer: &ScopeContext,
        scope: &str,
    ) -> Result<IssueCandidates, IssueTrackerError>;

    /// File an issue attributed to `login`.
    async fn create(
        &self,
        viewer: &ScopeContext,
        login: &str,
        scope: &str,
        draft: IssueDraft,
    ) -> Result<CreatedIssue, IssueTrackerError>;

    /// Comment as the app, under `login`'s name.
    async fn comment(
        &self,
        viewer: &ScopeContext,
        login: &str,
        scope: &str,
        key: &str,
        body: &str,
    ) -> Result<(), IssueTrackerError>;

    async fn update(
        &self,
        viewer: &ScopeContext,
        scope: &str,
        key: &str,
        edit: IssueEdit,
    ) -> Result<(), IssueTrackerError>;

    /// Move the issue to the team workflow state named `state`.
    async fn set_state(
        &self,
        viewer: &ScopeContext,
        scope: &str,
        key: &str,
        state: &str,
    ) -> Result<(), IssueTrackerError>;

    /// Every Task with an active Binding on the issue, unfiltered by access.
    async fn linked_tasks(
        &self,
        viewer: &ScopeContext,
        scope: &str,
        key: &str,
    ) -> Result<Vec<String>, IssueTrackerError>;
}

pub use moatless_tasks::task_turn::usage::{UsageBucket, UsageWindow};

/// Per-model token and cost totals, read from the turns a viewer may see.
///
/// T3's own servers scan the provider CLIs' on-disk transcripts; this
/// deployment has none, so it reads [`moatless_tasks::task_turn::usage::TurnUsage`].
#[async_trait]
pub trait UsageReporter: Send + Sync {
    async fn buckets(
        &self,
        viewer: &ScopeContext,
        window: &UsageWindow,
    ) -> Result<Vec<UsageBucket>, StoreError>;
}

/// One viewer's own stored T3 settings: a JSON object only they read or write.
///
/// Which keys it may hold is `server_settings`'s decision; this stores whatever
/// it is given.
#[async_trait]
pub trait ViewerSettingsStore: Send + Sync {
    /// The stored object; empty when the viewer saved nothing.
    async fn read(
        &self,
        user_id: &Uuid,
    ) -> Result<serde_json::Map<String, serde_json::Value>, StoreError>;

    /// Merges `patch` over the stored object, field by field in one write, and
    /// returns the result.
    async fn merge(
        &self,
        user_id: &Uuid,
        patch: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Map<String, serde_json::Value>, StoreError>;
}

#[cfg(test)]
mod tests {
    use super::AttachmentKind;
    use crate::attachments::{MAX_FILE_BYTES, MAX_IMAGE_BYTES};

    /// The member decides the ceiling, and the boundary is where a limit is
    /// either right or off by one. An image is held to the image maximum even
    /// though a file that size would be accepted.
    #[test]
    fn each_member_accepts_up_to_its_own_maximum() {
        assert!(AttachmentKind::Image.accepts("image/png", MAX_IMAGE_BYTES));
        assert!(!AttachmentKind::Image.accepts("image/png", MAX_IMAGE_BYTES + 1));
        assert!(AttachmentKind::File.accepts("application/pdf", MAX_FILE_BYTES));
        assert!(!AttachmentKind::File.accepts("application/pdf", MAX_FILE_BYTES + 1));
        assert!(!AttachmentKind::Image.accepts("image/png", MAX_FILE_BYTES));
    }

    /// The contract's minimum is one byte on both members, so a row recording
    /// an empty or negative size is not something either member can carry.
    #[test]
    fn neither_member_accepts_an_upload_with_no_bytes() {
        assert!(!AttachmentKind::Image.accepts("image/png", 0));
        assert!(!AttachmentKind::File.accepts("application/pdf", 0));
        assert!(!AttachmentKind::File.accepts("application/pdf", -1));
    }

    /// An image is restricted to the four types the mint would have signed for.
    /// A file takes any type — that is the whole difference between the members
    /// — so the check on a file is a size check alone.
    #[test]
    fn only_an_image_is_restricted_by_type() {
        for mime in ["image/gif", "image/jpeg", "image/png", "image/webp"] {
            assert!(AttachmentKind::Image.accepts(mime, 1024), "{mime}");
        }
        // Not one the union names, however plausibly image-shaped.
        assert!(!AttachmentKind::Image.accepts("image/svg+xml", 1024));
        assert!(!AttachmentKind::Image.accepts("application/pdf", 1024));
        assert!(AttachmentKind::File.accepts("application/octet-stream", 1024));
        assert!(AttachmentKind::File.accepts("image/svg+xml", 1024));
    }

    /// The mint lets the file member carry any type up to 50 MiB, image types
    /// included, so a large PNG sent as a file is allowed and accepted here.
    /// `projection::message_attachments` picks the member an attachment fits
    /// for the same reason — reading the mime type instead would silently drop
    /// it from the thread.
    #[test]
    fn the_file_member_takes_an_image_too_large_to_be_one() {
        assert!(AttachmentKind::File.accepts("image/png", MAX_IMAGE_BYTES + 1));
        assert!(AttachmentKind::File.accepts("image/png", MAX_FILE_BYTES));
        assert!(!AttachmentKind::File.accepts("image/png", MAX_FILE_BYTES + 1));
    }

    /// What a row records is what some other route stored, and mime types are
    /// not case-normalised on the way in everywhere.
    #[test]
    fn a_stored_type_is_matched_however_it_was_cased() {
        assert!(AttachmentKind::Image.accepts("IMAGE/PNG", 1024));
        assert!(AttachmentKind::Image.accepts("  image/png  ", 1024));
    }
}
