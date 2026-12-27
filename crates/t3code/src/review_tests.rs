use super::*;
use sandbox_proto::{GitRef, GitRepoRange, GitWorkingTreeFile};

fn range(prefix: &str, base: &str, head: &str) -> GitRepoRange {
    GitRepoRange {
        prefix: prefix.into(),
        base_ref: base.into(),
        head_ref: head.into(),
    }
}

fn preview(ranges: Vec<GitRepoRange>) -> GetGitDiffPreviewResponse {
    GetGitDiffPreviewResponse {
        working_tree_diff: "dirty".into(),
        working_tree_truncated: false,
        branch_diff: "committed".into(),
        branch_truncated: true,
        ranges,
        ..GetGitDiffPreviewResponse::default()
    }
}

fn git_ref(name: &str, remote: Option<&str>, current: bool, is_default: bool) -> GitRef {
    GitRef {
        name: name.into(),
        is_remote: remote.is_some(),
        remote_name: remote.unwrap_or_default().into(),
        current,
        is_default,
    }
}

fn listing(refs: Vec<GitRef>) -> ListGitRefsResponse {
    ListGitRefsResponse {
        is_repo: true,
        has_primary_remote: true,
        refs,
        truncated: false,
        repository: String::new(),
    }
}

fn request<'a>(cwd: &'a str, payload: &Value) -> RefRequest<'a> {
    let input = serde_json::from_value(payload.clone()).expect("a VcsListRefsInput");
    RefRequest::from_input(cwd, &input)
}

#[test]
fn both_scopes_are_offered_even_when_one_has_no_patch() {
    let empty = GetGitDiffPreviewResponse::default();
    let sources = sources(&empty);
    let sources = sources.as_array().expect("an array of sources");

    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0]["kind"], "working-tree");
    assert_eq!(sources[1]["kind"], "branch-range");
    assert_eq!(sources[1]["title"], "Against base branch");
    assert_eq!(sources[1]["baseRef"], Value::Null);
}

#[test]
fn a_single_repository_names_the_ref_each_scope_used() {
    let sources = sources(&preview(vec![range("repo", "origin/main", "feature")]));
    let branch = &sources.as_array().expect("an array")[1];

    assert_eq!(branch["baseRef"], "origin/main");
    assert_eq!(branch["headRef"], "feature");
    assert_eq!(branch["title"], "Against origin/main");
    assert_eq!(branch["truncated"], true);
}

/// One patch, several repositories: naming one repository's branch in the
/// header would describe most of the patch wrongly.
#[test]
fn repositories_that_disagree_name_no_ref_at_all() {
    let sources = sources(&preview(vec![
        range("one", "origin/main", "feature"),
        range("two", "origin/trunk", "feature"),
    ]));
    let branch = &sources.as_array().expect("an array")[1];

    assert_eq!(branch["baseRef"], Value::Null);
    assert_eq!(branch["headRef"], "feature", "these two do agree on HEAD");
    assert_eq!(branch["title"], "Against base branch");
}

#[test]
fn a_patch_is_identified_by_its_contents() {
    assert_eq!(sha256_hex(""), sha256_hex(""));
    assert_ne!(sha256_hex("a"), sha256_hex("b"));
    assert_eq!(sha256_hex("a").len(), 64, "sha-256 as hex");
}

#[test]
fn the_checked_out_branch_and_the_default_lead_the_first_page() {
    let refs = listing(vec![
        git_ref("aardvark", None, false, false),
        git_ref("origin/main", Some("origin"), false, true),
        git_ref("feature", None, true, false),
    ]);
    let payload = json!({ "includeMatchingRemoteRefs": true });
    let page = ref_page(&refs, &request("/moatless/tasks/t", &payload));

    let names: Vec<&str> = page["refs"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|reference| reference["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(names, vec!["feature", "origin/main", "aardvark"]);
    assert_eq!(page["totalCount"], 3);
    assert_eq!(page["nextCursor"], Value::Null);
}

#[test]
fn a_query_matches_a_name_in_any_case() {
    let refs = listing(vec![
        git_ref("Feature/One", None, false, false),
        git_ref("main", None, false, true),
    ]);
    let payload = json!({ "query": "FEAT" });
    let page = ref_page(&refs, &request("/moatless/tasks/t", &payload));

    assert_eq!(page["totalCount"], 1);
    assert_eq!(page["refs"][0]["name"], "Feature/One");
}

#[test]
fn a_page_reports_where_the_next_one_starts() {
    let refs = listing(vec![
        git_ref("a", None, false, false),
        git_ref("b", None, false, false),
        git_ref("c", None, false, false),
    ]);
    let first = json!({ "limit": 2 });
    let first = ref_page(&refs, &request("/moatless/tasks/t", &first));
    assert_eq!(first["nextCursor"], 2);
    assert_eq!(first["totalCount"], 3);

    let second = json!({ "limit": 2, "cursor": 2 });
    let second = ref_page(&refs, &request("/moatless/tasks/t", &second));
    assert_eq!(second["refs"].as_array().expect("an array").len(), 1);
    assert_eq!(second["nextCursor"], Value::Null);
}

#[test]
fn a_branch_and_its_upstream_are_one_row_unless_both_were_asked_for() {
    let refs = listing(vec![
        git_ref("main", None, true, true),
        git_ref("origin/main", Some("origin"), false, true),
        git_ref("upstream/main", Some("upstream"), false, false),
    ]);

    let folded = ref_page(&refs, &request("/moatless/tasks/t", &json!({})));
    let names: Vec<&str> = folded["refs"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|reference| reference["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(
        names,
        vec!["main", "upstream/main"],
        "only origin's copy of a local branch folds away"
    );

    let both = json!({ "includeMatchingRemoteRefs": true });
    let both = ref_page(&refs, &request("/moatless/tasks/t", &both));
    assert_eq!(both["totalCount"], 3);
}

#[test]
fn ref_kind_narrows_the_listing_to_one_namespace() {
    let refs = listing(vec![
        git_ref("main", None, true, true),
        git_ref("origin/other", Some("origin"), false, false),
    ]);

    let local = json!({ "refKind": "local", "includeMatchingRemoteRefs": true });
    assert_eq!(
        ref_page(&refs, &request("/moatless/tasks/t", &local))["totalCount"],
        1
    );
    let remote = json!({ "refKind": "remote", "includeMatchingRemoteRefs": true });
    let remote = ref_page(&refs, &request("/moatless/tasks/t", &remote));
    assert_eq!(remote["totalCount"], 1);
    assert_eq!(remote["refs"][0]["name"], "origin/other");
}

fn branches(names: &[(&str, bool)]) -> BranchListResponse {
    BranchListResponse {
        branches: names
            .iter()
            .map(|(name, is_default)| BranchEntry {
                name: (*name).to_string(),
                is_default: *is_default,
            })
            .collect(),
        default_branch: names
            .iter()
            .find(|(_, is_default)| *is_default)
            .map(|(name, _)| (*name).to_string()),
    }
}

#[test]
fn host_branches_keep_their_default_first_order_and_carry_no_checkout() {
    let response = branches(&[("main", true), ("feature", false)]);
    let page = branch_ref_page(&response, &request("/moatless/workspaces/ws-1", &json!({})));

    assert_eq!(page["refs"][0]["name"], "main");
    assert_eq!(page["refs"][0]["isDefault"], true);
    assert_eq!(page["refs"][0]["current"], false);
    assert_eq!(page["refs"][0]["worktreePath"], Value::Null);
    assert_eq!(page["refs"][1]["name"], "feature");
    assert_eq!(page["totalCount"], 2);
    assert_eq!(page["isRepo"], true);
    assert_eq!(page["nextCursor"], Value::Null);
}

#[test]
fn a_host_branch_query_matches_a_name_in_any_case() {
    let response = branches(&[("main", true), ("Feature/One", false)]);
    let payload = json!({ "query": "feat" });
    let page = branch_ref_page(&response, &request("/moatless/workspaces/ws-1", &payload));

    assert_eq!(page["totalCount"], 1);
    assert_eq!(page["refs"][0]["name"], "Feature/One");
}

#[test]
fn a_host_branch_page_reports_where_the_next_one_starts() {
    let response = branches(&[("main", true), ("a", false), ("b", false)]);
    let first = ref_page_json(&response, json!({ "limit": 2 }));
    assert_eq!(first["nextCursor"], 2);
    assert_eq!(first["totalCount"], 3);

    let second = ref_page_json(&response, json!({ "limit": 2, "cursor": 2 }));
    assert_eq!(second["refs"].as_array().expect("an array").len(), 1);
    assert_eq!(second["nextCursor"], Value::Null);
}

/// A host branch is a plain branch, so a request narrowed to remote refs is
/// answered with an empty page rather than every branch relabeled remote.
#[test]
fn host_branches_are_never_remote_refs() {
    let response = branches(&[("main", true)]);
    let payload = json!({ "refKind": "remote" });
    let page = branch_ref_page(&response, &request("/moatless/workspaces/ws-1", &payload));
    assert_eq!(page["totalCount"], 0);
}

fn ref_page_json(response: &BranchListResponse, payload: Value) -> Value {
    branch_ref_page(response, &request("/moatless/workspaces/ws-1", &payload))
}

// -- workspace_branches: the draft-thread branch listing ------------------

use crate::dao::{Conversation, MockConversationDao};
use crate::ports::{PullRequestError, ResolvedPullRequest};
use crate::workspace_listing::MockWorkspaceListing;
use async_trait::async_trait;
use moatless_types::agent::AgentProfile;

/// A branch source that answers with a fixed list, or a fixed failure.
struct StubBranches(Result<BranchListResponse, ()>);

impl StubBranches {
    fn new(answer: Result<BranchListResponse, ()>) -> Self {
        Self(answer)
    }
}

#[async_trait]
impl RepositoryBranchSource for StubBranches {
    async fn list_branches(
        &self,
        _viewer: &ScopeContext,
        _repository_id: &str,
    ) -> Result<BranchListResponse, BranchListError> {
        match &self.0 {
            Ok(response) => Ok(response.clone()),
            Err(()) => Err(BranchListError::Unavailable("connect your account".into())),
        }
    }
}

fn viewer() -> ScopeContext {
    ScopeContext::user("user-1")
}

/// A workspace DAO wired to answer with `primary`, the repository the
/// picker would list. `None` covers every reason there is nothing to list —
/// unreadable, gone, or repository-less — answered alike so none discloses
/// which.
fn workspaces(primary: Option<&str>) -> MockWorkspaceListing {
    let primary = primary.map(str::to_string);
    let mut dao = MockWorkspaceListing::new();
    dao.expect_primary_repository()
        .returning(move |_, _| Ok(primary.clone()));
    dao
}

fn project_root() -> RefRequest<'static> {
    RefRequest::from_input("/moatless/workspaces/ws-1", &VcsListRefsInput::default())
}

/// The picker of a draft thread reaches the primary repository's branches,
/// not a checkout that does not exist yet.
#[tokio::test]
async fn a_project_root_lists_the_primary_repositorys_branches() {
    let dao = workspaces(Some("repo-1"));
    let source = StubBranches::new(Ok(branches(&[("main", true), ("feature", false)])));
    let page = workspace_branches(
        &dao,
        &source,
        &viewer(),
        "/moatless/workspaces/ws-1",
        &project_root(),
    )
    .await
    .expect("a page of branches");

    assert_eq!(page["refs"][0]["name"], "main");
    assert_eq!(page["totalCount"], 2);
    assert_eq!(page["isRepo"], true);
}

/// A project root the viewer cannot be shown, and a workspace with no
/// repository, are the same empty answer — never a disclosure that the
/// workspace exists.
#[tokio::test]
async fn a_workspace_the_viewer_cannot_reach_lists_no_branches() {
    let dao = workspaces(None);
    let source = StubBranches::new(Ok(branches(&[("main", true)])));
    let result = workspace_branches(
        &dao,
        &source,
        &viewer(),
        "/moatless/workspaces/ws-1",
        &project_root(),
    )
    .await;
    assert!(matches!(result, Err(BranchListError::None)));
}

/// A repository whose git host would not answer surfaces its reason rather
/// than an empty list, so the "connect your account" prompt can land.
#[tokio::test]
async fn an_unavailable_git_host_is_surfaced_not_swallowed() {
    let dao = workspaces(Some("repo-1"));
    let source = StubBranches::new(Err(()));
    let result = workspace_branches(
        &dao,
        &source,
        &viewer(),
        "/moatless/workspaces/ws-1",
        &project_root(),
    )
    .await;
    assert!(matches!(result, Err(BranchListError::Unavailable(_))));
}

#[test]
fn a_status_snapshot_carries_both_halves_the_contract_wants() {
    let snapshot = status_snapshot(
        &GetGitStatusResponse {
            repository: String::new(),
            is_repo: true,
            ref_name: "feature".into(),
            is_default_ref: false,
            has_primary_remote: true,
            has_upstream: true,
            ahead_count: 2,
            behind_count: 1,
            ahead_of_default_count: 5,
            has_working_tree_changes: true,
            working_tree_files: vec![
                GitWorkingTreeFile {
                    path: "repo/a.rs".into(),
                    insertions: 3,
                    deletions: 1,
                },
                GitWorkingTreeFile {
                    path: "repo/b.rs".into(),
                    insertions: 4,
                    deletions: 0,
                },
            ],
        },
        None,
    );

    assert_eq!(snapshot["_tag"], "snapshot");
    assert_eq!(snapshot["local"]["refName"], "feature");
    assert_eq!(snapshot["local"]["hasWorkingTreeChanges"], true);
    assert_eq!(snapshot["local"]["workingTree"]["insertions"], 7);
    assert_eq!(snapshot["local"]["workingTree"]["deletions"], 1);
    assert_eq!(snapshot["remote"]["aheadCount"], 2);
    assert_eq!(snapshot["remote"]["aheadOfDefaultCount"], 5);
    assert_eq!(snapshot["remote"]["pr"], Value::Null);
}

fn bound_pr(state_kind: &str) -> BoundPullRequest {
    numbered_bound_pr(7, state_kind)
}

fn numbered_bound_pr(number: u64, state_kind: &str) -> BoundPullRequest {
    BoundPullRequest {
        provider: moatless_types::source_control::SourceControlProviderKind::Github,
        host: "github.com".into(),
        number,
        repository: "acme/web".into(),
        title: "Add widgets".into(),
        url: format!("https://github.com/acme/web/pull/{number}"),
        base_ref: "main".into(),
        head_ref: "feature".into(),
        state_kind: state_kind.into(),
        merge_queue: None,
        status_read_at: chrono::Utc::now(),
    }
}

#[test]
fn a_summary_carries_the_merge_queue_only_while_queued() {
    use moatless_types::pull_request_conversation::{MergeQueueEntry, MergeQueueState};
    let mut pr = bound_pr("open");
    let summary = pull_request_summary_json("ws-1", "acme/web", &pr);
    assert!(summary.get("mergeQueue").is_none());
    pr.merge_queue = Some(MergeQueueEntry {
        state: MergeQueueState::Queued,
        position: 4,
    });
    let summary = pull_request_summary_json("ws-1", "acme/web", &pr);
    assert_eq!(
        summary["mergeQueue"],
        json!({ "state": "queued", "position": 4 })
    );
}

/// The singular `pr` field reports the newest binding a person can still
/// act on, so a Task that opened a second pull request stops reporting
/// whichever one the binding query happened to return first.
#[test]
fn the_primary_pull_request_prefers_a_live_binding_over_a_newer_settled_one() {
    let bound = vec![
        numbered_bound_pr(11, "open"),
        numbered_bound_pr(42, "merged"),
    ];
    assert_eq!(primary_pull_request(&bound).map(|pr| pr.number), Some(11));
}

#[test]
fn the_primary_pull_request_takes_the_newest_of_several_live_bindings() {
    let bound = vec![
        numbered_bound_pr(11, "open"),
        numbered_bound_pr(42, "draft"),
    ];
    assert_eq!(primary_pull_request(&bound).map(|pr| pr.number), Some(42));
}

/// Every binding settled still reports one, so a merged pull request stays
/// on the toolbar instead of the surface going blank.
#[test]
fn the_primary_pull_request_falls_back_to_the_newest_settled_binding() {
    let bound = vec![
        numbered_bound_pr(11, "closed"),
        numbered_bound_pr(42, "merged"),
    ];
    assert_eq!(primary_pull_request(&bound).map(|pr| pr.number), Some(42));
}

#[test]
fn no_bindings_report_no_primary_pull_request() {
    assert!(primary_pull_request(&[]).is_none());
}

#[test]
fn a_bound_pull_request_is_reported_with_its_branches() {
    let pr = bound_pr("open");
    let remote = remote_status(&GetGitStatusResponse::default(), Some(&pr));
    assert_eq!(remote["pr"]["number"], 7);
    assert_eq!(remote["pr"]["baseRef"], "main");
    assert_eq!(remote["pr"]["headRef"], "feature");
    assert_eq!(remote["pr"]["state"], "open");
    assert_eq!(remote["pr"]["isDraft"], false);
}

/// T3's `VcsStatusChangeRequestState` has no `draft`, so a draft binding
/// reports as `open` and says so in `isDraft`.
#[test]
fn a_draft_binding_reports_as_open() {
    let pr = bound_pr("draft");
    let remote = remote_status(&GetGitStatusResponse::default(), Some(&pr));
    assert_eq!(remote["pr"]["state"], "open");
    assert_eq!(remote["pr"]["isDraft"], true);
}

#[test]
fn merged_and_closed_bindings_keep_their_state() {
    assert_eq!(
        remote_status(&GetGitStatusResponse::default(), Some(&bound_pr("merged")))["pr"]["state"],
        "merged"
    );
    assert_eq!(
        remote_status(&GetGitStatusResponse::default(), Some(&bound_pr("closed")))["pr"]["state"],
        "closed"
    );
}

#[test]
fn a_task_with_no_binding_reports_a_null_pull_request() {
    let remote = remote_status(&GetGitStatusResponse::default(), None);
    assert_eq!(remote["pr"], Value::Null);
}

/// The contract requires `refName` to be a non-empty string or null, and a
/// detached HEAD has no name to give.
#[test]
fn a_detached_head_reports_no_branch_rather_than_an_empty_one() {
    let snapshot = status_snapshot(
        &GetGitStatusResponse {
            is_repo: true,
            ..GetGitStatusResponse::default()
        },
        None,
    );
    assert_eq!(snapshot["local"]["refName"], Value::Null);
    assert_eq!(snapshot["local"]["workingTree"]["files"], json!([]));
}

/// The four states a person cannot act on, against the two this deployment
/// owns. Getting the second group wrong hides a broken backend behind a
/// branch picker that merely looks empty.
#[test]
fn only_a_sandbox_nobody_can_ask_makes_an_empty_ref_list_honest() {
    assert!(refs_are_quiet(&WorkspaceAccessError::NoWorktree));
    assert!(refs_are_quiet(&WorkspaceAccessError::Unaddressable));
    assert!(refs_are_quiet(&WorkspaceAccessError::NotRunning(
        SandboxError::NotReady("t-1".into())
    )));
    assert!(refs_are_quiet(&WorkspaceAccessError::Sandbox(
        SandboxError::Unsupported {
            operation: "list_git_refs".into(),
            source: Box::new(tonic::Status::unimplemented("unknown method")),
        }
    )));

    assert!(!refs_are_quiet(&WorkspaceAccessError::Sandbox(
        SandboxError::Grpc {
            operation: "list_git_refs".into(),
            source: Box::new(tonic::Status::internal("boom")),
        }
    )));
    assert!(!refs_are_quiet(&WorkspaceAccessError::Database(
        sqlx::Error::RowNotFound
    )));
}

/// `vcs.refreshStatus` returns what the stream's two halves merge into, so
/// a refresh and a poll cannot disagree about the same repository.
#[test]
fn a_refresh_returns_the_halves_of_a_snapshot_merged_into_one_object() {
    let status = GetGitStatusResponse {
        is_repo: true,
        ref_name: "feature".into(),
        has_upstream: true,
        ahead_count: 2,
        ..GetGitStatusResponse::default()
    };
    let snapshot = status_snapshot(&status, None);
    let flat = flat_status(&status, None);

    for (key, value) in snapshot["local"]
        .as_object()
        .into_iter()
        .chain(snapshot["remote"].as_object())
        .flatten()
    {
        assert_eq!(&flat[key], value, "{key} differs from the snapshot's");
    }
    assert!(flat.get("_tag").is_none(), "a result, not a stream event");
}

// -- pullRequests.summary: the linked thread's live fields ----------------

/// A binding source that answers with fixed Task-to-pull-request pairs and
/// records every Task id `bound_pull_requests` was asked to resolve, so a
/// test can prove resolution ran only after authorization.
struct StubBoundPullRequests {
    bound: Vec<(String, BoundPullRequest)>,
    resolved: std::sync::Mutex<Vec<String>>,
}

impl StubBoundPullRequests {
    fn new(bound: Vec<(String, BoundPullRequest)>) -> Self {
        Self {
            bound,
            resolved: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn resolved(&self) -> Vec<String> {
        self.resolved.lock().unwrap().clone()
    }
}

#[async_trait]
impl BoundPullRequestSource for StubBoundPullRequests {
    async fn bound_pull_requests(&self, task_id: &str) -> Vec<BoundPullRequest> {
        self.resolved.lock().unwrap().push(task_id.to_string());
        self.bound
            .iter()
            .filter(|(bound_task_id, _)| bound_task_id == task_id)
            .map(|(_, pr)| pr.clone())
            .collect()
    }

    async fn tasks_bound_to(
        &self,
        host: Option<String>,
        repository: &str,
        _number: u64,
    ) -> Option<crate::ports::BoundTasks> {
        let host = host
            .as_deref()
            .unwrap_or(moatless_types::source_control::GITHUB_HOST);
        let matching: Vec<&BoundPullRequest> = self
            .bound
            .iter()
            .map(|(_, pr)| pr)
            .filter(|pr| pr.host == host)
            .collect();
        let first = matching.first()?;
        let (owner, name) = repository.split_once('/')?;
        Some(crate::ports::BoundTasks {
            repo: moatless_types::source_control::SourceControlRepo::new(
                first.provider,
                host,
                owner,
                name,
            ),
            task_ids: self
                .bound
                .iter()
                .filter(|(_, pr)| pr.host == host)
                .map(|(task_id, _)| task_id.clone())
                .collect(),
        })
    }

    async fn resolve_pull_request(
        &self,
        _viewer: &ScopeContext,
        _repository_id: &str,
        _reference: &str,
    ) -> Result<ResolvedPullRequest, PullRequestError> {
        unreachable!("the summary resolves no reference")
    }

    async fn open_pull_request_for_head(
        &self,
        _viewer: &ScopeContext,
        _repository_id: &str,
        _head: &str,
    ) -> Option<ResolvedPullRequest> {
        unreachable!("the summary looks up no head")
    }
}

/// The summary path reads nothing off the row but its id — it is an access
/// answer, not a projection — so the rest is left at its empty value.
pub(crate) fn a_conversation(task_id: &str) -> Conversation {
    Conversation {
        task_id: task_id.to_string(),
        workspace_id: Some("ws-1".to_string()),
        name: None,
        branch: None,
        agent_profile: AgentProfile::ClaudeCode.into(),
        created_at: "2026-07-01T09:00:00.000Z".to_string(),
        created_at_db: None,
        updated_at: None,
        closed_at: None,
        visibility: moatless_types::task::Visibility::Private,
        owner_name: None,
        turn_number: None,
        turn_status: None,
        turn_started_at: None,
        turn_ended_at: None,
        turn_stop_unresponsive_at: None,
        turn_error: None,
        turn_error_reason: None,
        turn_error_resets_at: None,
        child_count: 0,
        sandbox_desired_state_raw: None,
        sandbox_stop_reason_raw: None,
        sandbox_started_at: None,
        sandbox_updated_at: None,
        running_commands: 0,
        mirrored_commands: Vec::new(),
        latest_user_message_at: None,
        latest_queued_message_at: None,
        assistant_model: None,
        requested_model: None,
        pending_question: false,
        pending_plan: false,
        pending_approval_at: None,
        runtime_mode_raw: None,
        parent_task_id: None,
        parent_relation: None,
        fork_at_turn: None,
        side_chat: false,
        settled_override: None,
        settled_at: None,
        snoozed_until: None,
        snoozed_at: None,
        last_read_at: None,
        pinned_at: None,
        pin_order_key: None,
        active_order_key: None,
        active_order_at: None,
        auto_settle_disabled_at: None,
        group_id: None,
        group_name: None,
        pull_requests: None,
        issues: None,
        tags: Vec::new(),
    }
}

fn readable_conversations(readable: bool) -> MockConversationDao {
    let mut dao = MockConversationDao::new();
    dao.expect_readable_by_ids().returning(move |_, task_ids| {
        Ok(if readable {
            task_ids.iter().map(|id| a_conversation(id)).collect()
        } else {
            Vec::new()
        })
    });
    dao
}

fn summary_target(host: Option<&'static str>) -> PullRequestTarget<'static> {
    PullRequestTarget {
        project_id: "ws-1",
        host,
        repository: "acme/web",
        number: 7,
    }
}

/// A pull request on a Forgejo host is summarized as Forgejo's, and only
/// under the host it was named with.
#[tokio::test]
async fn a_forgejo_pull_request_is_summarized_as_forgejos() {
    let forgejo = BoundPullRequest {
        provider: moatless_types::source_control::SourceControlProviderKind::Forgejo,
        host: "git.example.com".into(),
        url: "https://git.example.com/acme/web/pulls/7".into(),
        ..bound_pr("open")
    };
    let bound = StubBoundPullRequests::new(vec![("task-a".to_string(), forgejo)]);
    let conversations = readable_conversations(true);
    let summary = pull_request_summary(
        &conversations,
        &bound,
        &viewer(),
        &summary_target(Some("git.example.com")),
    )
    .await
    .ok()
    .expect("a readable task answers");
    assert_eq!(summary["provider"], "forgejo");
    assert_eq!(summary["url"], "https://git.example.com/acme/web/pulls/7");
    let on_github =
        pull_request_summary(&conversations, &bound, &viewer(), &summary_target(None)).await;
    assert!(matches!(on_github, Err(PullRequestSummaryError::Unknown)));
}

async fn summary(state_kind: &str, readable: bool) -> Result<Value, PullRequestSummaryError> {
    let bound = StubBoundPullRequests::new(vec![("task-a".to_string(), bound_pr(state_kind))]);
    pull_request_summary(
        &readable_conversations(readable),
        &bound,
        &viewer(),
        &summary_target(None),
    )
    .await
}

/// Every field of T3's `PullRequestSummary` comes off the binding, so the
/// sidebar's per-thread status check reaches no git host.
#[tokio::test]
async fn a_linked_pull_request_is_summarized_from_its_binding() {
    let summary = summary("open", true)
        .await
        .ok()
        .expect("a readable task answers");
    assert_eq!(summary["provider"], "github");
    assert_eq!(summary["projectId"], "ws-1");
    assert_eq!(summary["repository"], "acme/web");
    assert_eq!(summary["number"], 7);
    assert_eq!(summary["title"], "Add widgets");
    assert_eq!(summary["url"], "https://github.com/acme/web/pull/7");
    assert_eq!(summary["state"], "open");
    assert_eq!(summary["isDraft"], false);
    assert_eq!(summary["headBranch"], "feature");
    assert_eq!(summary["baseBranch"], "main");
    assert!(
        summary["updatedAt"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z'))
    );
}

/// The sidebar and the composer's pull-request menu tell a draft from an
/// open pull request by `isDraft` alone, since both report `state` as
/// `open`.
#[tokio::test]
async fn a_draft_pull_request_is_summarized_as_a_draft() {
    let summary = summary("draft", true)
        .await
        .ok()
        .expect("a readable task answers");
    assert_eq!(summary["state"], "open");
    assert_eq!(summary["isDraft"], true);
}

/// The bound Task is the access rule: a viewer who cannot read it is told
/// the same thing as one asking about a pull request nothing is bound to.
#[tokio::test]
async fn a_pull_request_on_an_unreadable_task_is_not_summarized() {
    assert!(matches!(
        summary("open", false).await,
        Err(PullRequestSummaryError::Unknown)
    ));
}

#[tokio::test]
async fn a_pull_request_nothing_is_bound_to_is_not_summarized() {
    let result = pull_request_summary(
        &readable_conversations(true),
        &StubBoundPullRequests::new(Vec::new()),
        &viewer(),
        &summary_target(None),
    )
    .await;
    assert!(matches!(result, Err(PullRequestSummaryError::Unknown)));
}

/// Resolving a binding refreshes it on the Task creator's GitHub token, so
/// it must not run for a Task the viewer cannot read: otherwise naming an
/// arbitrary reference spends another user's token and discloses a Task
/// exists.
#[tokio::test]
async fn an_unreadable_task_is_never_resolved() {
    let bound = StubBoundPullRequests::new(vec![("task-a".to_string(), bound_pr("open"))]);
    let result = pull_request_summary(
        &readable_conversations(false),
        &bound,
        &viewer(),
        &summary_target(None),
    )
    .await;
    assert!(matches!(result, Err(PullRequestSummaryError::Unknown)));
    assert!(
        bound.resolved().is_empty(),
        "resolved a binding before authorizing the viewer: {:?}",
        bound.resolved()
    );
}

// -- bound_to_checkout: which bound pull requests a checkout shows ---------

struct NoSandboxes;

#[async_trait]
impl SandboxConnector for NoSandboxes {
    async fn sandbox_client(
        &self,
        task_id: &str,
    ) -> Result<sandbox_proto::client::SandboxClient, SandboxError> {
        Err(SandboxError::NotReady(task_id.to_string()))
    }
}

fn placed(
    mount_name: &str,
    is_primary: bool,
) -> moatless_workspaces::workspace::models::PlacedCheckout {
    moatless_workspaces::workspace::models::PlacedCheckout {
        repository_id: format!("repo-{mount_name}"),
        name: mount_name.to_string(),
        mount_name: mount_name.to_string(),
        remote_url: format!("git@github.com:acme/{mount_name}.git"),
        is_primary,
    }
}

fn bound_in(repository: &str, number: u64) -> BoundPullRequest {
    BoundPullRequest {
        repository: repository.into(),
        ..numbered_bound_pr(number, "open")
    }
}

async fn bound_numbers(cwd: &str) -> Vec<u64> {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_readable_by_id()
        .returning(|_, task_id| {
            let mut conversation = crate::dao::running_conversation(task_id);
            conversation.workspace_id = Some("ws-1".into());
            Ok(Some(conversation))
        });
    let mut workspaces = MockWorkspaceListing::new();
    workspaces
        .expect_checkouts()
        .returning(|_, _| Ok(vec![placed("api", true), placed("web", false)]));
    let pull_requests = StubBoundPullRequests::new(vec![
        ("task-1".into(), bound_in("acme/api", 1)),
        ("task-1".into(), bound_in("Acme/Web", 2)),
    ]);
    let reads = StatusReads {
        conversations: &conversations,
        workspaces: &workspaces,
        sandboxes: &NoSandboxes,
        pull_requests: &pull_requests,
    };
    let checkout = workspace::addressed_checkout(&conversations, &viewer(), cwd)
        .await
        .expect("an addressable checkout");
    bound_to_checkout(&reads, &viewer(), &checkout)
        .await
        .expect("the bindings are read")
        .into_iter()
        .map(|pr| pr.number)
        .collect()
}

/// A repository section shows only the pull requests opened against its own
/// remote; the thread's worktree keeps every binding.
#[tokio::test]
async fn a_repository_checkout_shows_only_its_own_repositorys_pull_requests() {
    assert_eq!(bound_numbers("/moatless/tasks/task-1/web").await, [2]);
    assert_eq!(bound_numbers("/moatless/tasks/task-1/api").await, [1]);
    assert_eq!(bound_numbers("/moatless/tasks/task-1").await, [1, 2]);
}

/// A directory the Workspace places no repository at matches no binding,
/// rather than borrowing the Task's.
#[tokio::test]
async fn a_directory_the_workspace_places_nothing_at_shows_no_pull_request() {
    assert!(
        bound_numbers("/moatless/tasks/task-1/docs")
            .await
            .is_empty()
    );
}

fn changed(path: &str, change: GitFileChange, fingerprint: &str) -> GitDiffFile {
    GitDiffFile {
        path: path.into(),
        change: change.into(),
        additions: 2,
        deletions: 1,
        fingerprint: fingerprint.into(),
    }
}

#[test]
fn a_scope_listed_in_place_of_its_patch_defers_it() {
    let sources = sources(&GetGitDiffPreviewResponse {
        working_tree_files: vec![
            changed("repo/a.rs", GitFileChange::Changed, "stamp"),
            changed("repo/b.rs", GitFileChange::New, ""),
        ],
        ..preview(Vec::new())
    });

    assert_eq!(sources[0]["patchesDeferred"], true);
    assert_eq!(
        sources[0]["files"],
        json!([
            {
                "path": "repo/a.rs",
                "previousPath": null,
                "changeType": "change",
                "additions": 2,
                "deletions": 1,
                "fingerprint": "stamp"
            },
            {
                "path": "repo/b.rs",
                "previousPath": null,
                "changeType": "new",
                "additions": 2,
                "deletions": 1
            }
        ])
    );
    let keys = sources[1].as_object().expect("the branch source");
    assert!(!keys.contains_key("patchesDeferred") && !keys.contains_key("files"));
}

/// An edit that keeps every count the same still changes what a client caches by.
#[test]
fn a_deferred_scope_s_hash_moves_with_a_fingerprint() {
    let hash = |fingerprint: &str| {
        sources(&GetGitDiffPreviewResponse {
            working_tree_files: vec![changed("a.rs", GitFileChange::Changed, fingerprint)],
            ..GetGitDiffPreviewResponse::default()
        })[0]["diffHash"]
            .clone()
    };
    assert_eq!(hash("one"), hash("one"));
    assert_ne!(hash("one"), hash("two"));
}

fn group(payload: Value) -> Result<Option<FileGroup>, WorkspaceAccessError> {
    let input: DiffPreviewInput = serde_json::from_value(payload).expect("a review input");
    FileGroup::from_input(&input)
}

#[test]
fn a_group_of_one_comparison_is_read_and_any_other_is_refused() {
    let file =
        |path: &str, kind: &str| json!({ "path": path, "previousPath": null, "sourceKind": kind });

    assert!(
        group(json!({ "metadataOnly": true }))
            .expect("a preview")
            .is_none()
    );
    let read = group(json!({ "files": [file("a", "branch-range"), file("b", "branch-range")] }))
        .expect("a group")
        .expect("files");
    assert_eq!(read.scope, GitDiffScope::Branch);
    assert_eq!(read.paths, ["a", "b"]);
    let read = group(json!({ "file": file("a", "working-tree") }))
        .expect("a file")
        .expect("files");
    assert_eq!(read.paths, ["a"]);

    let too_many: Vec<Value> = (0..33)
        .map(|n| file(&n.to_string(), "branch-range"))
        .collect();
    for refused in [
        json!([]),
        json!(too_many),
        json!([file("a", "commit")]),
        json!([file("a", "working-tree"), file("b", "branch-range")]),
        json!([file("", "working-tree")]),
    ] {
        assert!(group(json!({ "files": refused })).is_err(), "{refused}");
    }
}

#[test]
fn a_group_answers_one_source_per_file_and_leaves_out_the_rest() {
    let files = |paths: &[&str]| FileGroup {
        scope: GitDiffScope::Branch,
        paths: paths.iter().map(ToString::to_string).collect(),
    };
    let patch = GitDiffFilePatch {
        file: Some(changed("a.rs", GitFileChange::Changed, "stamp")),
        diff: "patch".into(),
        truncated: true,
    };

    let answered = file_sources(&files(&["a.rs", "b.rs"]), vec![patch], Some("main".into()));
    assert_eq!(answered.as_array().map(Vec::len), Some(1));
    assert_eq!(answered[0]["kind"], "branch-range");
    assert_eq!(answered[0]["baseRef"], "main");
    assert_eq!(answered[0]["diff"], "patch");
    assert_eq!(answered[0]["truncated"], true);
    assert_eq!(answered[0]["files"][0]["path"], "a.rs");

    assert_eq!(
        file_sources(&files(&["a.rs", "b.rs"]), Vec::new(), None),
        json!([])
    );
    let unchanged = file_sources(&files(&["a.rs"]), Vec::new(), None);
    assert_eq!(unchanged[0]["diff"], "");
    assert_eq!(unchanged[0]["files"], json!([]));
}
