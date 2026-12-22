use super::*;
use moatless_types::source_control::SourceControlProviderKind;

/// GitHub's definition for a github.com repository; for any other, a
/// Forgejo-shaped one offering what Forgejo's driver does.
pub(crate) fn definition_of(repo: &SourceControlRepo) -> Definition {
    let mut definition = moatless_source_control_github::definition();
    if repo.provider() != SourceControlProviderKind::Github {
        definition.kind = repo.provider();
        definition.label = "Forgejo";
        definition.capabilities = Capabilities {
            reply_in_thread: false,
            resolve_thread: false,
            draft: false,
            stacks: false,
            search: false,
            check_runs: false,
            auto_merge: true,
            review_summary_required_on_request_changes: true,
            actions_api: true,
            delete_branch: false,
            range_comments: false,
            reviewer_search: false,
            artifacts: false,
        };
    }
    definition
}

fn github() -> Definition {
    definition_of(&SourceControlRepo::github("acme", "app"))
}

fn forgejo() -> Definition {
    definition_of(&SourceControlRepo::new(
        SourceControlProviderKind::Forgejo,
        "git.example.com",
        "acme",
        "app",
    ))
}

fn overview() -> PullRequestOverview {
    PullRequestOverview {
        number: 7,
        title: "Move the picker".into(),
        body: "Why it moves.".into(),
        url: "https://github.com/acme/app/pull/7".into(),
        state: "open".into(),
        head_ref: "feat/picker".into(),
        head_sha: "headsha".into(),
        base_ref: "main".into(),
        base_sha: "basesha".into(),
        created_at: Some("2026-10-01T09:00:00Z".into()),
        ..Default::default()
    }
}

fn target() -> PullRequestTarget<'static> {
    PullRequestTarget {
        project_id: "ws-1",
        host: None,
        repository: "Acme/App",
        number: 7,
    }
}

#[test]
fn detail_offers_nothing_the_viewer_may_not_do() {
    let detail = detail_json(
        &target(),
        &github(),
        "Acme",
        &overview(),
        &PullRequestStatus::default(),
    );
    assert_eq!(detail["capabilities"]["diff"], true);
    assert_eq!(detail["viewerPermissions"]["actions"], json!([]));
    assert_eq!(detail["viewerPermissions"]["comment"], false);
    assert_eq!(detail["workspaceRoot"], nominal_path::nominal_root("ws-1"));
    assert_eq!(detail["repository"], "Acme/App");
    assert_eq!(detail["headSha"], "headsha");
    assert_eq!(detail["updatedAt"], detail["createdAt"]);
    assert_eq!(detail["author"], Value::Null);
    assert_eq!(detail["mergeability"], "unknown");
}

#[test]
fn detail_carries_the_status_read_beside_it() {
    use moatless_types::pull_request_conversation::{
        PullRequestActor, PullRequestCheck, PullRequestCheckStatus, PullRequestLabel,
    };
    let status = PullRequestStatus {
        labels: vec![PullRequestLabel {
            name: "bug".into(),
            color: Some("d73a4a".into()),
        }],
        requested_reviewers: vec![PullRequestActor {
            login: "copilot".into(),
            is_bot: true,
            ..Default::default()
        }],
        checks: vec![PullRequestCheck {
            name: "lint".into(),
            status: PullRequestCheckStatus::ActionRequired,
            description: None,
            url: None,
            required: None,
        }],
        ..Default::default()
    };
    let detail = detail_json(&target(), &github(), "Acme", &overview(), &status);
    assert_eq!(
        detail["labels"],
        json!([{ "name": "bug", "color": "d73a4a" }])
    );
    assert_eq!(
        detail["reviewers"],
        json!([{ "login": "copilot", "name": null, "avatarUrl": null, "isBot": true }])
    );
    assert_eq!(
        detail["checks"],
        json!([{ "name": "lint", "status": "action-required", "description": null, "url": null }])
    );
}

/// `ws-1` places `project_repository`, or `acme/api` then `acme/app` when it
/// is `"acme/api+acme/app"`; no Task is bound to
/// the pull request, so a fallback finds nothing. `fallback` is how many
/// times the bindings are asked.
async fn reach_with(
    project_repository: Option<&str>,
    fallback: usize,
) -> Result<SourceControlRepo, PullRequestReviewError> {
    reach_with_tasks(project_repository, &[], fallback).await
}

/// [`reach_with`], where `ws-1`'s readable Tasks work in `task_repositories`.
async fn reach_with_tasks(
    project_repository: Option<&str>,
    task_repositories: &[&str],
    fallback: usize,
) -> Result<SourceControlRepo, PullRequestReviewError> {
    let mut host =
        crate::pull_request_list::tests::ProjectRepositories::new(match project_repository {
            Some("acme/app") => |_| Ok(vec!["acme/app".to_string()]),
            Some("acme/api+acme/app") => |_| Ok(vec!["acme/api".into(), "acme/app".into()]),
            Some(_) => |_| Ok(vec!["acme/api".to_string()]),
            None => |_| Ok(Vec::new()),
        });
    host.task_repositories = task_repositories.iter().map(ToString::to_string).collect();
    let mut bound = crate::ports::MockBoundPullRequestSource::new();
    bound
        .expect_tasks_bound_to()
        .times(fallback)
        .returning(|_, _, _| None);
    let conversations = crate::dao::MockConversationDao::new();
    let viewer = ScopeContext::user("user-1".to_string());
    reach_through(&host, &conversations, &bound, &viewer, &target()).await
}

#[tokio::test]
async fn a_pull_request_in_the_projects_primary_repository_is_reached_through_it() {
    let reached = reach_with(Some("acme/app"), 0).await.unwrap();
    assert_eq!(reached.to_string(), "acme/app");
}

#[tokio::test]
async fn a_pull_request_in_a_projects_other_repository_is_reached_through_it() {
    let reached = reach_with(Some("acme/api+acme/app"), 0).await.unwrap();
    assert_eq!(reached.to_string(), "acme/app");
}

#[tokio::test]
async fn a_pull_request_in_another_repository_needs_a_bound_task() {
    let reached = reach_with(Some("acme/api"), 1).await;
    assert!(matches!(reached, Err(PullRequestReviewError::Unknown)));
}

#[tokio::test]
async fn an_unreadable_project_falls_back_to_a_bound_task() {
    let reached = reach_with(None, 1).await;
    assert!(matches!(reached, Err(PullRequestReviewError::Unknown)));
}

#[tokio::test]
async fn a_pull_request_in_a_repository_a_task_works_in_is_reached_through_the_project() {
    let reached = reach_with_tasks(Some("acme/api"), &["Acme/App"], 0)
        .await
        .unwrap();
    assert_eq!(reached.to_string(), "Acme/App");
}

/// [`reach_through`] for a pull request outside `ws-1`'s repositories, bound
/// to `task-b` in `ws-2`, which the viewer reads when `readable`.
async fn reach_through_bound_task(
    readable: bool,
) -> Result<SourceControlRepo, PullRequestReviewError> {
    let host = crate::pull_request_list::tests::ProjectRepositories::new(|_| {
        Ok(vec!["acme/api".to_string()])
    });
    let mut bound = crate::ports::MockBoundPullRequestSource::new();
    bound.expect_tasks_bound_to().times(1).returning(|_, _, _| {
        Some(crate::ports::BoundTasks {
            repo: SourceControlRepo::github("Acme", "App"),
            task_ids: vec!["task-b".to_string()],
        })
    });
    // A cold binding refreshes from GitHub on every read; reaching needs none.
    bound.expect_bound_pull_requests().never();
    let mut conversations = crate::dao::MockConversationDao::new();
    conversations
        .expect_readable_by_ids()
        .returning(move |_, ids| {
            Ok(ids
                .iter()
                .filter(|_| readable)
                .map(|id| crate::review::tests::a_conversation(id))
                .map(|conversation| Conversation {
                    workspace_id: Some("ws-2".to_string()),
                    ..conversation
                })
                .collect())
        });
    let viewer = ScopeContext::user("user-1".to_string());
    reach_through(&host, &conversations, &bound, &viewer, &target()).await
}

#[tokio::test]
async fn a_bound_task_is_reached_without_refreshing_its_bindings() {
    let reached = reach_through_bound_task(true).await.unwrap();
    assert_eq!(reached, SourceControlRepo::github("Acme", "App"));
}

#[tokio::test]
async fn a_bound_task_the_viewer_cannot_read_reaches_nothing() {
    let reached = reach_through_bound_task(false).await;
    assert!(matches!(reached, Err(PullRequestReviewError::Unknown)));
}

#[test]
fn a_writer_is_offered_what_github_lets_them_do() {
    use moatless_types::pull_request_conversation::PullRequestViewerRights;
    let status = PullRequestStatus {
        viewer: Some(PullRequestViewerRights {
            can_write: true,
            can_triage: true,
            can_update: true,
            can_merge_now: true,
            auto_merge_allowed: true,
            squash_merge_allowed: true,
            auto_merge_method: Some("squash".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let detail = detail_json(&target(), &github(), "Acme", &overview(), &status);
    let permissions = &detail["viewerPermissions"];
    // Mergeable now, so no auto-merge to arm; the branch is not theirs.
    assert_eq!(
        permissions["actions"],
        json!([
            "merge",
            "disable-auto-merge",
            "ready",
            "draft",
            "close",
            "reopen"
        ])
    );
    assert_eq!(permissions["resolve"], true);
    assert_eq!(permissions["labels"], true);
    assert!(permissions.get("updateMethods").is_none());
    assert_eq!(
        detail["mergeCapabilities"],
        json!({ "merge": false, "squash": true, "rebase": false })
    );
    assert_eq!(detail["autoMergeEnabled"], true);
    assert_eq!(detail["autoMergeMethod"], "squash");
}

#[test]
fn an_author_cannot_approve_their_own_pull_request() {
    use moatless_types::pull_request_conversation::PullRequestViewerRights;
    let status = PullRequestStatus {
        viewer: Some(PullRequestViewerRights {
            did_author: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let detail = detail_json(&target(), &github(), "Acme", &overview(), &status);
    let permissions = &detail["viewerPermissions"];
    assert_eq!(permissions["verdicts"], json!(["comment"]));
    assert_eq!(permissions["resolve"], true);
    assert_eq!(permissions["requestReviewers"], false);
    assert_eq!(permissions["actions"], json!([]));
}

#[test]
fn forgejo_is_offered_only_what_its_driver_can_do() {
    use moatless_types::pull_request_conversation::PullRequestViewerRights;
    let status = PullRequestStatus {
        viewer: Some(PullRequestViewerRights {
            can_write: true,
            can_triage: true,
            can_update: true,
            can_delete_branch: true,
            can_update_branch: true,
            auto_merge_allowed: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let detail = detail_json(&target(), &forgejo(), "Acme", &overview(), &status);
    assert_eq!(detail["provider"], "forgejo");
    let capabilities = &detail["capabilities"];
    assert_eq!(
        capabilities["actions"],
        json!([
            "merge",
            "close",
            "reopen",
            "update-branch",
            "enable-auto-merge",
            "disable-auto-merge"
        ])
    );
    assert_eq!(capabilities["review"]["reply"], false);
    assert_eq!(capabilities["review"]["resolve"], false);
    assert_eq!(capabilities["review"]["rangeComment"], false);
    assert_eq!(capabilities["reviewers"]["searchCandidates"], false);
    assert_eq!(capabilities["deleteBranch"], false);
    assert_eq!(capabilities["artifacts"], false);
    let permissions = &detail["viewerPermissions"];
    assert_eq!(
        permissions["actions"],
        json!([
            "merge",
            "enable-auto-merge",
            "disable-auto-merge",
            "close",
            "reopen",
            "update-branch"
        ])
    );
    assert_eq!(permissions["resolve"], false);
    assert_eq!(permissions["updateMethods"], json!(["merge"]));
}

#[tokio::test]
async fn a_named_host_reaches_only_its_own_repository() {
    let host = crate::pull_request_list::tests::ProjectRepositories::new(|_| {
        Ok(vec!["acme/app".to_string()])
    });
    let mut bound = crate::ports::MockBoundPullRequestSource::new();
    bound
        .expect_tasks_bound_to()
        .times(1)
        .returning(|_, _, _| None);
    let conversations = crate::dao::MockConversationDao::new();
    let viewer = ScopeContext::user("user-1".to_string());
    let elsewhere = PullRequestTarget {
        host: Some("git.example.com"),
        ..target()
    };
    let reached = reach_through(&host, &conversations, &bound, &viewer, &elsewhere).await;
    assert!(matches!(reached, Err(PullRequestReviewError::Unknown)));
}

/// GitHub drops a pull request's `autoMergeRequest` once it is queued, and T3
/// shows the queue only on one that reads as armed.
#[test]
fn a_queued_pull_request_reads_as_queued_and_armed() {
    use moatless_types::pull_request_conversation::MergeQueueState;
    let status = PullRequestStatus {
        viewer: Some(PullRequestViewerRights {
            can_write: true,
            ..Default::default()
        }),
        merge_queue: Some(MergeQueueEntry {
            state: MergeQueueState::AwaitingChecks,
            position: 3,
        }),
        ..Default::default()
    };
    let detail = detail_json(&target(), &github(), "Acme", &overview(), &status);
    assert_eq!(
        detail["mergeQueue"],
        json!({ "state": "awaiting-checks", "position": 3 })
    );
    assert_eq!(detail["autoMergeEnabled"], true);
    assert!(detail.get("autoMergeMethod").is_none());
    assert!(detail.get("mergeQueueRemoval").is_none());
    assert_eq!(
        detail["viewerPermissions"]["actions"],
        json!(["merge", "disable-auto-merge"])
    );
}

#[test]
fn a_pull_request_the_queue_dropped_says_why() {
    use moatless_types::pull_request_conversation::MergeQueueRemoval;
    let status = PullRequestStatus {
        viewer: Some(PullRequestViewerRights::default()),
        merge_queue_removal: Some(MergeQueueRemoval {
            id: "RFMQE_1".into(),
            removed_at: "2026-12-21T22:10:35Z".into(),
            reason: None,
        }),
        ..Default::default()
    };
    let detail = detail_json(&target(), &github(), "Acme", &overview(), &status);
    assert_eq!(
        detail["mergeQueueRemoval"],
        json!({ "id": "RFMQE_1", "removedAt": "2026-12-21T22:10:35Z", "reason": null })
    );
    assert!(detail.get("mergeQueue").is_none());
    assert_eq!(detail["autoMergeEnabled"], false);
}

fn artifact_page() -> PullRequestArtifactPage {
    PullRequestArtifactPage {
        items: vec![
            PullRequestArtifact {
                number: 1,
                name: "Coverage".into(),
                author: Some("octocat".into()),
                markdown: Some("# 91%".into()),
                updated_at: "2026-12-18T09:00:00Z".into(),
                ..Default::default()
            },
            PullRequestArtifact {
                number: 2,
                name: "Trace".into(),
                commit_sha: Some("0a1b2c3".into()),
                html: Some("<script>steal()</script>".into()),
                updated_at: "2026-12-18T10:00:00Z".into(),
                ..Default::default()
            },
        ],
        has_next_page: true,
    }
}

#[test]
fn artifacts_are_listed_without_their_html() {
    assert_eq!(
        artifacts_json(artifact_page(), None),
        json!({
            "items": [
                { "number": 1, "name": "Coverage", "author": "octocat", "commitSha": null, "markdown": "# 91%" },
                { "number": 2, "name": "Trace", "author": null, "commitSha": "0a1b2c3", "markdown": null,
                  "htmlUpdatedAt": "2026-12-18T10:00:00Z" },
            ],
            "hasNextPage": true,
        })
    );
}

#[test]
fn an_artifacts_html_is_answered_only_at_the_version_listed() {
    let version = |updated_at: &str| ArtifactVersion {
        number: 2,
        updated_at: updated_at.into(),
    };
    assert_eq!(
        artifacts_json(artifact_page(), Some(&version("2026-12-18T10:00:00Z"))),
        json!({ "items": [], "hasNextPage": true, "html": "<script>steal()</script>" })
    );
    assert_eq!(
        artifacts_json(artifact_page(), Some(&version("2026-12-17T10:00:00Z"))),
        json!({ "items": [], "hasNextPage": true })
    );
}

/// The payload T3 sends to open one HTML artifact; `number` names the pull
/// request outside `html` and the artifact inside it.
#[test]
fn an_artifacts_request_names_a_page_and_one_html_version() {
    let input: PullRequestArtifactsInput = serde_json::from_value(json!({
        "projectId": "ws-1",
        "repository": "Acme/App",
        "number": 7,
        "page": 2,
        "headSha": "0a1b2c3",
        "html": { "number": 2, "updatedAt": "2026-12-18T10:00:00Z" },
    }))
    .unwrap();
    assert_eq!(input.reference.target().unwrap().number, 7);
    assert_eq!(input.page, Some(2));
    assert_eq!(input.head_sha.as_deref(), Some("0a1b2c3"));
    assert_eq!(input.html.unwrap().number, 2);
}
